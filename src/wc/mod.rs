//! The working tree: what to record (rules), what it looked like (state),
//! finding changes (scan) and writing a recorded state back into it (apply).

pub mod apply;
pub mod dir;
pub mod rules;
pub mod scan;
pub mod state;
