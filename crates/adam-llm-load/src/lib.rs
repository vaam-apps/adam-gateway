//! The load test of the model gateway's compact stream. It measures L1 (the compact answer stream of
//! ADR-0058), **not** slices 1 and 2 of the load study: the gateway under test is the one binary the
//! workspace builds today, behind a stub upstream.
//!
//! The parts: [`stub`] (the upstream), [`clients`] (N streams held constant), [`otlp`] (receives the gateway's
//! metrics), [`procfs`] (CPU, RSS and descriptors of the gateway process), [`report`] (percentiles and targets).

pub mod clients;
pub mod flags;
pub mod otlp;
pub mod procfs;
pub mod report;
pub mod stub;
