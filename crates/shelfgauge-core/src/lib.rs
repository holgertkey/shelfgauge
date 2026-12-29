//! shelfgauge core: the book model, the reader split, HTML rendering and search within
//! a book, and what the hub's reader app shares with the library besides: account
//! addresses, the keys derived from a hub password, the sealed records and key slots, the
//! public-key constructions (sealing to a key, letters, signatures), the letters between
//! people, and a library's catalog with its search.
//!
//! This is the part of shelfgauge that runs both on the server and on the reading
//! device: it builds for `wasm32-unknown-unknown`, so a book renders the same in the
//! hub's reader as on the instance. It never parses a book file and does no IO; the
//! parsers, storage and the web server are in the `shelfgauge` crate, which re-exports
//! these modules at the same paths (`shelfgauge::format::model`, ...).

#![warn(missing_docs)]

pub mod access;
pub mod address;
pub mod annotations;
pub mod card;
pub mod catalog;
pub mod config;
pub mod crypto;
pub mod fold;
pub mod format;
pub mod group;
pub mod keys;
pub mod mail;
pub mod mailbox;
pub mod network;
pub mod password;
pub mod personal_export;
pub mod pow;
pub mod publication;
pub mod qr;
pub mod recovery;
pub mod render;
