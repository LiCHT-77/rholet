pub const EVENT: &str = "event";
/// The connection fell behind and its queued events were dropped. Subscribe again to get a
/// fresh snapshot.
pub const LAGGED: &str = "events.lagged";
/// The session was stopped on purpose. A connection that ends without it means a crash or a
/// network failure.
pub const CLOSED: &str = "session.closed";
