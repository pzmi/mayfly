//! Fixture: the program inside the guest links the host's kernel, so a host type becomes part of
//! the guest contract unseen (ADR 0097).

pub fn four() -> u32 {
    mayfly_domain::double(2)
}
