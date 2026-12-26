//! `snodra-catalog`: Snodra Server's schema catalogue add-on. It keeps the history of every
//! contract the hubs see and checks each new document version against the recorded ones under
//! the type's compatibility policy ([`compat`]).

pub mod compat;

/// The service name the add-on registers as.
pub const SERVICE: &str = "snodra-catalog";
