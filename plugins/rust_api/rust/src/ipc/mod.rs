mod unsupported;

pub use unsupported::Server;

#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Connected { pid: Option<u32> },
    Message(Vec<u8>),
    Disconnected { error: Option<String> },
    Failed(String),
}

/// Returns false once nobody listens any more, which ends the server.
pub type EventSink = Box<dyn Fn(Event) -> bool + Send>;
