//! Domain logic for OpenWF-Launcher.
//!
//! This crate contains behavior that does not need a window, a webview, or
//! network access to be tested. The desktop application supplies concrete
//! adapters such as HTTP fetching, filesystem roots, and process control.

pub mod catalog;
pub mod file_names;
pub mod operations;
pub mod recipes;
pub mod runtime;
pub mod updates;
