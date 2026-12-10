//! DarkWire on the CardputerZero. `--sim DIR` runs it on a host, as every
//! Gh0st app does; there the keyring may be absent, and tokens last the run.

#![forbid(unsafe_code)]

use darkwire_cardputer::app::Keys;
use darkwire_cardputer::pages::sessions::root;

fn main() {
    gh0st_app::run(root(Box::new(Keys::connect())));
}
