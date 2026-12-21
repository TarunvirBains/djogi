//! Concrete [`Publisher`](super::Publisher) implementations.
//!
//! [`NotifyPublisher`] (Postgres `NOTIFY`) is the only built-in publisher.
//! Implement [`Publisher`](super::Publisher) in your application to deliver
//! outbox rows to any other transport.

pub mod notify;

// These transports are private placeholders. NotifyPublisher is the only
// built-in publisher available to applications.
//
// `dead_code` is allowed on each declaration because nothing constructs the
// placeholder types: the modules are compiled only so that builds enabling
// every feature keep type-checking and linting them.
#[cfg(feature = "__unstable-outbox-redis")]
#[allow(dead_code)]
mod redis;

#[cfg(feature = "__unstable-outbox-kafka")]
#[allow(dead_code)]
mod kafka;

#[cfg(feature = "__unstable-outbox-nats")]
#[allow(dead_code)]
mod nats;

// Convenience re-export so callers can write
// `djogi::outbox::publishers::NotifyPublisher` without the sub-path.
pub use notify::NotifyPublisher;
