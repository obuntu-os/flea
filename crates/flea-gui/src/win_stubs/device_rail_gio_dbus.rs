//! Windows stub for GVFS D-Bus shortcut (always delegates to fallback).
use super::process::{Control, Event, Job};

pub(super) fn run_fast_or(
    job: Job,
    control: &Control,
    send: &async_channel::Sender<Event>,
    fallback: fn(Job, &Control, &async_channel::Sender<Event>),
) {
    fallback(job, control, send);
}
