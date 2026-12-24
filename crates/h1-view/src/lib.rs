//! The reader for people: a tiny web server on this machine that draws a document, and the page
//! that shows it.

mod book;
mod desk;
mod http;
mod json;
pub mod png;
mod search;
mod server;

pub use server::{Options, Viewer, load, open_browser};
