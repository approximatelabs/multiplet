//! The node link's WebSocket connection: the shared `link::websocket` module's client side
//! (the node dials the control plane).
pub use ::link::websocket::{connect, is_closed, Message, WebSocket};
