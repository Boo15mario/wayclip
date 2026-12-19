//! Clipboard monitoring using the ext-data-control-v1 protocol.
//!
//! Ported from zwlr_data_control_manager_v1 (wlroots) to the
//! standardised ext_data_control_manager_v1 (wayland-protocols
//! staging), which is the variant Mir / MiracleWM advertises.
//! The two protocols have the same device/offer event model, so the
//! port is confined to the protocol bindings in this file.

use super::ClipboardEvent;
use anyhow::{anyhow, Result};
use std::io::Read;
use std::os::fd::AsFd;
use tokio::sync::mpsc;
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
};

/// Returns true when any MIME type in the offer matches one of the
/// configured ignore patterns. A pattern matches when it appears as
/// a substring of an offered MIME type (case-insensitive). This is
/// checked against the ENTIRE offer before any content is read, so
/// an offer carrying e.g. `x-kde-passwordManagerHint` alongside
/// `text/plain` is never captured.
pub fn offer_is_ignored(offered_mime_types: &[String], ignore_patterns: &[String]) -> bool {
    offered_mime_types.iter().any(|mime| {
        let mime = mime.to_ascii_lowercase();
        ignore_patterns
            .iter()
            .any(|pattern| !pattern.is_empty() && mime.contains(&pattern.to_ascii_lowercase()))
    })
}

/// Read at most `max_entry_size + 1` bytes from `reader`. Returns
/// `None` when the transfer exceeds `max_entry_size` (the extra byte
/// is how oversize is detected); the rest of the stream is never
/// read, so an unbounded sender cannot exhaust memory.
pub fn read_bounded(reader: &mut impl Read, max_entry_size: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut content = Vec::new();
    reader
        .take(max_entry_size.saturating_add(1))
        .read_to_end(&mut content)?;
    if content.len() as u64 > max_entry_size {
        return Ok(None);
    }
    Ok(Some(content))
}

/// Monitor the clipboard for changes.
pub fn monitor(
    tx: mpsc::Sender<ClipboardEvent>,
    ignore_mime_patterns: Vec<String>,
    max_entry_size: u64,
) -> Result<()> {
    let conn = Connection::connect_to_env()?;
    let display = conn.display();

    let mut event_queue: EventQueue<ClipboardState> = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut state = ClipboardState::new(tx, ignore_mime_patterns, max_entry_size);

    display.get_registry(&qh, ());

    // Initial roundtrip to get globals
    event_queue.roundtrip(&mut state)?;

    if state.data_control_manager.is_none() {
        return Err(anyhow!(
            "Compositor does not support ext-data-control protocol"
        ));
    }

    // Create data device for the seat
    if let (Some(manager), Some(seat)) = (&state.data_control_manager, &state.seat) {
        let _device = manager.get_data_device(seat, &qh, ());
    }

    // Do another roundtrip to ensure device is ready
    event_queue.roundtrip(&mut state)?;

    // Event loop
    loop {
        event_queue.blocking_dispatch(&mut state)?;
    }
}

struct ClipboardState {
    tx: mpsc::Sender<ClipboardEvent>,
    data_control_manager: Option<ExtDataControlManagerV1>,
    seat: Option<WlSeat>,
    current_offer: Option<ExtDataControlOfferV1>,
    offered_mime_types: Vec<String>,
    ignore_mime_patterns: Vec<String>,
    max_entry_size: u64,
}

impl ClipboardState {
    fn new(
        tx: mpsc::Sender<ClipboardEvent>,
        ignore_mime_patterns: Vec<String>,
        max_entry_size: u64,
    ) -> Self {
        Self {
            tx,
            data_control_manager: None,
            seat: None,
            current_offer: None,
            offered_mime_types: Vec::new(),
            ignore_mime_patterns,
            max_entry_size,
        }
    }

    fn receive_clipboard(&mut self) {
        let Some(offer) = self.current_offer.take() else {
            return;
        };

        // Privacy filter: check the ENTIRE offer's MIME types BEFORE
        // requesting or reading any content. An offer carrying a
        // password-manager hint must never be captured.
        if offer_is_ignored(&self.offered_mime_types, &self.ignore_mime_patterns) {
            tracing::debug!(
                "Ignoring offer: matches ignore_mime_patterns ({} types offered)",
                self.offered_mime_types.len()
            );
            offer.destroy();
            return;
        }

        // Select best MIME type
        let mime_type = wayclip_common::select_best_mime_type(&self.offered_mime_types);
        let Some(mime_type) = mime_type else {
            tracing::debug!("No suitable MIME type offered");
            return;
        };

        // Create pipe
        let (read_fd, write_fd) = match nix::unistd::pipe() {
            Ok(fds) => fds,
            Err(e) => {
                tracing::error!("Failed to create pipe: {}", e);
                return;
            }
        };

        // Request the data
        offer.receive(mime_type.to_string(), write_fd.as_fd());

        // Important: destroy the offer after requesting
        offer.destroy();

        // Drop write fd after sending to compositor
        drop(write_fd);

        // Read data in a separate thread to not block the wayland event loop
        let mime_type = mime_type.to_string();
        let tx = self.tx.clone();
        let max_entry_size = self.max_entry_size;

        std::thread::spawn(move || {
            let mut file = std::fs::File::from(read_fd);

            // Bounded read: never buffer more than the configured
            // maximum entry size (plus one detection byte); oversized
            // transfers are discarded without being stored.
            let content = match read_bounded(&mut file, max_entry_size) {
                Ok(Some(content)) => content,
                Ok(None) => {
                    tracing::debug!(
                        "Ignoring clipboard transfer exceeding max entry size ({} bytes)",
                        max_entry_size
                    );
                    return;
                }
                Err(e) => {
                    tracing::error!("Failed to read clipboard data: {}", e);
                    return;
                }
            };

            if content.is_empty() {
                tracing::debug!("Clipboard content is empty, ignoring");
                return;
            }

            let event = ClipboardEvent {
                content,
                mime_type,
                source_app: None,
            };

            let _ = tx.blocking_send(event);
        });
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for ClipboardState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "ext_data_control_manager_v1" => {
                    let manager =
                        registry.bind::<ExtDataControlManagerV1, _, _>(name, version.min(1), qh, ());
                    state.data_control_manager = Some(manager);
                }
                "wl_seat" => {
                    let seat = registry.bind::<WlSeat, _, _>(name, version, qh, ());
                    state.seat = Some(seat);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for ClipboardState {
    fn event(
        _state: &mut Self,
        _proxy: &WlSeat,
        _event: <WlSeat as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // We don't need to handle seat events
    }
}

impl Dispatch<ExtDataControlManagerV1, ()> for ClipboardState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtDataControlManagerV1,
        _event: <ExtDataControlManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Manager has no events
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for ClipboardState {
    fn event(
        state: &mut Self,
        _proxy: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                // New offer, start collecting MIME types
                state.current_offer = Some(id);
                state.offered_mime_types.clear();
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                if id.is_some() {
                    // Selection changed, receive the data
                    state.receive_clipboard();
                }
            }
            ext_data_control_device_v1::Event::Finished => {
                // Device is no longer valid
                tracing::warn!("Data control device finished");
            }
            ext_data_control_device_v1::Event::PrimarySelection { .. } => {
                // We're not monitoring primary selection
            }
            _ => {}
        }
    }

    // Tell wayland-client how to create child objects for DataOffer events
    event_created_child!(ClipboardState, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for ClipboardState {
    fn event(
        state: &mut Self,
        _proxy: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            state.offered_mime_types.push(mime_type);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patterns() -> Vec<String> {
        vec!["x-kde-passwordManagerHint".to_string()]
    }

    #[test]
    fn offer_with_password_manager_hint_is_rejected() {
        // The hint travels alongside a normal text type; the whole
        // offer must be rejected before content is read.
        let offered = vec![
            "text/plain;charset=utf-8".to_string(),
            "x-kde-passwordManagerHint".to_string(),
        ];
        assert!(offer_is_ignored(&offered, &patterns()));
    }

    #[test]
    fn plain_text_offer_is_not_rejected() {
        let offered = vec!["text/plain;charset=utf-8".to_string()];
        assert!(!offer_is_ignored(&offered, &patterns()));
    }

    #[test]
    fn read_bounded_discards_oversized_transfer() {
        let data = vec![b'x'; 4096];
        let mut cursor = std::io::Cursor::new(data);
        assert_eq!(read_bounded(&mut cursor, 1024).unwrap(), None);

        let mut cursor = std::io::Cursor::new(b"hello".to_vec());
        assert_eq!(
            read_bounded(&mut cursor, 1024).unwrap(),
            Some(b"hello".to_vec())
        );
    }
}
