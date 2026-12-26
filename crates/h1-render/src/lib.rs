//! Page rendering: content interpreter, colour, images, shadings and the compositor.

pub mod canvas;
pub mod clip;
pub mod code;
pub use h1_color::color;
pub mod content;
mod digits;
pub use h1_color::function;
pub mod interp;
pub mod page;
pub use h1_ps as ps;
pub mod region;
pub mod rtl;
mod seam;
pub mod shade;
mod speck;
pub mod tape;
pub mod tex;
mod tiles;
pub mod textpage;

pub use page::{Fine, Rendered, Renderer};
pub use region::PageFrame;
pub use tape::Pixels;
pub use textpage::{PageText, TextChar, TextExtractor, TextLine};
