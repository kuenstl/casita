//! Internet radios with a Frontier Silicon chipset (the ones the UNDOK
//! app controls, such as Hama's DIR series), over their HTTP interface
//! "FSAPI" on the local network.

mod adapter;
mod fsapi;

pub use adapter::{RadioAdapter, RadioOptions};
pub use fsapi::{FsError, Radio};
