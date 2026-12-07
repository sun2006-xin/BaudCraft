fn main() {
    let default_cfg = baudcraft_core::SerialConfig::default();
    let initial_state = baudcraft_transports::TransportState::default();
    let event_slot_bytes = std::mem::size_of::<baudcraft_protocols::DecodedEvent>();
    println!(
        "BaudCraft bootstrap ready (baud: {} bps, state: {:?}, codec event slot: {}B)",
        default_cfg.baud_rate, initial_state, event_slot_bytes
    );
}
