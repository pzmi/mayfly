//! Fixture: a log line whose message is a template: the VM's name is formatted into it, so
//! the event has no fixed name to search for and its data is in no field.

pub fn gone(vm: &str) {
    tracing::warn!("vm {} vanished", vm);
}
