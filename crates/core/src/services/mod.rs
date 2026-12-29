//! The features paired devices offer each other, one [`Service`] each. See
//! [`crate::peer`] for how to write one.
//!
//! [`Service`]: crate::peer::Service

pub mod battery;
pub mod core;
pub mod files;

pub use self::{battery::Battery, core::Core, files::Files};
