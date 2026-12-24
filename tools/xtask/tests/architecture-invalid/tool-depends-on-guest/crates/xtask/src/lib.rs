//! Fixture: a tool of the host, in no plane, links the program inside the guest, so the two share
//! code unseen (ADR 0097).

pub fn four() -> u32 {
    mayfly_launcher::two() * 2
}
