//! ALT (landmark) table construction: used by the builder, and by the service when it
//! expands a compact snapshot ([`crate::snapshot::compact`]).
pub mod components;
pub mod dijkstra;
pub mod landmarks;
