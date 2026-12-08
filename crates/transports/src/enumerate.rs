use std::cmp::Ordering;

use baudcraft_core::{PortInfo, TransportError};
use serialport::{SerialPortInfo, SerialPortType};

/// Enumerates physical and virtual serial ports currently attached to the host.
///
/// Extracts USB `VID:PID`, product description, and hardware serial number metadata
/// so the session supervisor can re-identify devices even if the OS reassigns their
/// `COMx` number across hot-plug cycles.
pub fn enumerate_serial_ports() -> Result<Vec<PortInfo>, TransportError> {
    let raw_ports = serialport::available_ports().map_err(map_enumeration_error)?;
    let mut ports: Vec<PortInfo> = raw_ports.into_iter().map(map_serial_port_info).collect();
    ports.sort_by(compare_port_names);
    Ok(ports)
}

pub(crate) fn map_enumeration_error(err: serialport::Error) -> TransportError {
    match err.kind() {
        serialport::ErrorKind::Io(std::io::ErrorKind::PermissionDenied) => {
            TransportError::PermissionDenied
        }
        _ => TransportError::Io(format!("failed to enumerate serial ports: {err}")),
    }
}

pub(crate) fn map_serial_port_info(info: SerialPortInfo) -> PortInfo {
    match info.port_type {
        SerialPortType::UsbPort(usb) => {
            let serial_number = clean_non_empty(usb.serial_number);
            let product = clean_non_empty(usb.product);
            let manufacturer = clean_non_empty(usb.manufacturer);

            let description = match (product, manufacturer) {
                (Some(prod), _) => prod,
                (None, Some(mfg)) => format!("{mfg} USB Serial ({:04X}:{:04X})", usb.vid, usb.pid),
                (None, None) => format!("USB Serial ({:04X}:{:04X})", usb.vid, usb.pid),
            };

            PortInfo {
                port_name: info.port_name,
                description,
                vid_pid: Some((usb.vid, usb.pid)),
                serial_number,
            }
        }
        SerialPortType::PciPort => PortInfo {
            port_name: info.port_name,
            description: "PCI Serial Port".to_string(),
            vid_pid: None,
            serial_number: None,
        },
        SerialPortType::BluetoothPort => PortInfo {
            port_name: info.port_name,
            description: "Bluetooth Serial Port".to_string(),
            vid_pid: None,
            serial_number: None,
        },
        SerialPortType::Unknown => PortInfo {
            port_name: info.port_name,
            description: "Serial Port".to_string(),
            vid_pid: None,
            serial_number: None,
        },
    }
}

fn clean_non_empty(opt: Option<String>) -> Option<String> {
    opt.and_then(|raw| {
        let trimmed = raw.trim().trim_matches('\0').trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn parse_com_index(port_name: &str) -> Option<u32> {
    let trimmed = port_name.trim();
    let stripped = trimmed.strip_prefix(r"\\.\").unwrap_or(trimmed);
    let bytes = stripped.as_bytes();
    if bytes.len() > 3 && bytes[..3].eq_ignore_ascii_case(b"COM") {
        stripped.get(3..)?.parse::<u32>().ok()
    } else {
        None
    }
}

fn compare_port_names(a: &PortInfo, b: &PortInfo) -> Ordering {
    match (parse_com_index(&a.port_name), parse_com_index(&b.port_name)) {
        (Some(idx_a), Some(idx_b)) => idx_a
            .cmp(&idx_b)
            .then_with(|| a.port_name.cmp(&b.port_name)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.port_name.cmp(&b.port_name),
    }
}

#[cfg(test)]
mod tests {
    use serialport::UsbPortInfo;

    use super::*;

    #[test]
    fn test_enumerate_serial_ports_live_host_does_not_fail() {
        let ports = enumerate_serial_ports().expect("host port enumeration should succeed");
        for p in &ports {
            assert!(!p.port_name.trim().is_empty());
            assert!(!p.description.trim().is_empty());
        }
    }

    #[test]
    fn test_map_usb_pci_bluetooth_unknown_and_natural_com_ordering() {
        let raw = vec![
            SerialPortInfo {
                port_name: "COM15".to_string(),
                port_type: SerialPortType::UsbPort(UsbPortInfo {
                    vid: 0x1A86,
                    pid: 0x7523,
                    serial_number: Some("  CH340-SN01 \0 ".to_string()),
                    manufacturer: Some("wch.cn".to_string()),
                    product: Some("USB-SERIAL CH340".to_string()),
                }),
            },
            SerialPortInfo {
                port_name: "COM3".to_string(),
                port_type: SerialPortType::UsbPort(UsbPortInfo {
                    vid: 0x10C4,
                    pid: 0xEA60,
                    serial_number: Some("   ".to_string()),
                    manufacturer: None,
                    product: None,
                }),
            },
            SerialPortInfo {
                port_name: "COM1".to_string(),
                port_type: SerialPortType::PciPort,
            },
            SerialPortInfo {
                port_name: "COM8".to_string(),
                port_type: SerialPortType::BluetoothPort,
            },
            SerialPortInfo {
                port_name: "CNCA0".to_string(),
                port_type: SerialPortType::Unknown,
            },
        ];

        let mut mapped: Vec<PortInfo> = raw.into_iter().map(map_serial_port_info).collect();
        mapped.sort_by(compare_port_names);

        let names: Vec<&str> = mapped.iter().map(|p| p.port_name.as_str()).collect();
        assert_eq!(names, vec!["COM1", "COM3", "COM8", "COM15", "CNCA0"]);

        assert_eq!(mapped[1].vid_pid, Some((0x10C4, 0xEA60)));
        assert_eq!(mapped[1].serial_number, None);
        assert_eq!(mapped[1].description, "USB Serial (10C4:EA60)");

        assert_eq!(mapped[3].vid_pid, Some((0x1A86, 0x7523)));
        assert_eq!(mapped[3].serial_number.as_deref(), Some("CH340-SN01"));
        assert_eq!(mapped[3].description, "USB-SERIAL CH340");
    }

    #[test]
    fn test_compare_port_names_handles_multibyte_utf8_without_panic() {
        let raw = vec![
            SerialPortInfo {
                port_name: "A蓝牙".to_string(),
                port_type: SerialPortType::BluetoothPort,
            },
            SerialPortInfo {
                port_name: "串口1".to_string(),
                port_type: SerialPortType::Unknown,
            },
            SerialPortInfo {
                port_name: "COM10".to_string(),
                port_type: SerialPortType::Unknown,
            },
            SerialPortInfo {
                port_name: "COM蓝牙".to_string(),
                port_type: SerialPortType::BluetoothPort,
            },
            SerialPortInfo {
                port_name: "蓝".to_string(),
                port_type: SerialPortType::BluetoothPort,
            },
            SerialPortInfo {
                port_name: r"\\.\com2".to_string(),
                port_type: SerialPortType::Unknown,
            },
        ];

        assert_eq!(parse_com_index("A蓝牙"), None);
        assert_eq!(parse_com_index("串口1"), None);
        assert_eq!(parse_com_index("COM蓝牙"), None);
        assert_eq!(parse_com_index("蓝"), None);
        assert_eq!(parse_com_index(r"\\.\com2"), Some(2));
        assert_eq!(parse_com_index("COM10"), Some(10));

        let mut mapped: Vec<PortInfo> = raw.into_iter().map(map_serial_port_info).collect();
        mapped.sort_by(compare_port_names);

        let names: Vec<&str> = mapped.iter().map(|p| p.port_name.as_str()).collect();
        assert_eq!(
            names,
            vec![r"\\.\com2", "COM10", "A蓝牙", "COM蓝牙", "串口1", "蓝"]
        );
    }
}
