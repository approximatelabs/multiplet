//! Agent-facing wording. Kept here so tests pin the exact text.

use crate::memreclaim::errors::{Error, Result};

/// What a reclaim answered, as the agents are told.
pub const CAUSES: [(&str, &str); 3] = [
    ("host", "The host ran short of memory"),
    ("pool", "The VMs on this host together reached the memory set aside for them"),
    ("demand", "Another fleet needed memory this VM had been lent to start"),
];

/// The text of ``cause``; an unknown cause reads as the host's.
pub fn cause_text(cause: &str) -> &'static str {
    CAUSES.iter().find(|(key, _)| *key == cause).map_or(CAUSES[0].1, |(_, text)| text)
}

/// A whole number as the agents' text has always shown it (ties to even).
fn round0(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// The guest's own figures (balloon statistics), as the agents are told.
pub fn guest_memory(total: Option<f64>, available: Option<f64>) -> String {
    let Some(total) = total else { return "its memory figures could not be read".into() };
    let mut text = format!("the VM now has {} MiB of RAM", round0(total));
    if let Some(available) = available {
        text += &format!(", {} MiB of it available", round0(available));
    }
    text
}

/// A reclaim that took memory the guest was using landed.
pub fn reclaim_notice(
    vm_id: &str,
    guarantee: impl std::fmt::Display,
    limit: impl std::fmt::Display,
    reclaimed: Option<f64>,
    cause: Option<&str>,
    total: Option<f64>,
    available: Option<f64>,
) -> Result<String> {
    let taken = round0(reclaimed.unwrap_or(0.0));
    Ok(format!(
        "Memory notice for your VM {vm_id}: it is guaranteed {guarantee} MiB of RAM \
         and may burst up to {limit} MiB while the host has spare memory. \
         {}, so it took back {taken} MiB this VM held above its guarantee \
         (the VM gives up cache first; its own out-of-memory killer may have stopped \
         a process using more), and {}. The VM is still up and its files are intact. \
         Memory above the guarantee comes back when the host has room again.",
        cause_text(cause.unwrap_or("")),
        guest_memory(total, available)
    ))
}

/// Why a guest's own OOM killer ran, as the agents are told.
pub const GUEST_OOM_CAUSES: [(&str, &str); 5] = [
    ("reclaim", "the host had just taken memory back from it"),
    ("ceiling", "it used all the memory it may have (its {limit} MiB limit)"),
    ("held", "it needed more memory and the host could not lend more right now"),
    ("grant", "it used all the memory it had been lent ({grant} MiB) before more could be lent"),
    ("guarantee", "it used all of its {guarantee} MiB guarantee"),
];

pub fn guest_oom_notice(
    vm_id: &str,
    cause: &str,
    guarantee: impl std::fmt::Display,
    limit: impl std::fmt::Display,
    grant: impl std::fmt::Display,
    total: Option<f64>,
    available: Option<f64>,
) -> Result<String> {
    let template = GUEST_OOM_CAUSES
        .iter()
        .find(|(key, _)| *key == cause)
        .map(|(_, text)| *text)
        .ok_or_else(|| Error::key(cause))?;
    let why = match cause {
        "ceiling" => template.replace("{limit}", &limit.to_string()),
        "grant" => template.replace("{grant}", &grant.to_string()),
        "guarantee" => template.replace("{guarantee}", &guarantee.to_string()),
        _ => template.to_string(),
    };
    Ok(format!(
        "Memory notice for your VM {vm_id}: its own out-of-memory killer stopped a process \
         because {why}; {}. The VM is still up and its \
         files are intact. Re-run anything that was stopped, ideally within the \
         {guarantee} MiB guarantee.",
        guest_memory(total, available)
    ))
}

pub fn preempt_notice(vm_id: &str, guarantee: impl std::fmt::Display, limit: impl std::fmt::Display) -> String {
    format!(
        "Your VM {vm_id} was reaped: it was using more than its guaranteed {guarantee} \
         MiB of RAM (limit {limit} MiB) and the host needed the memory back. It is \
         restarting from its disk and will be back in a moment, at its {guarantee} MiB \
         guarantee; memory above that returns when the host has room. Files on its disk \
         and in its volumes are kept, but processes that were running on it were stopped. \
         Sorry for the pre-empted work."
    )
}

/// A VM killed ``reclaim.restart_limit`` times is not lent burst again.
pub fn held_notice(vm_id: &str, guarantee: impl std::fmt::Display) -> String {
    format!(
        "Your VM {vm_id} was restarted for memory as often as allowed, so it now stays at its \
         {guarantee} MiB guarantee: the host lends it no memory above that, and the same work \
         cannot get it restarted again. Keep work within the guarantee."
    )
}
