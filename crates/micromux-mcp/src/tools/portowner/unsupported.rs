//! Leaves a port's listener unnamed where micromux has no way to find it.

use super::PortOwner;

pub(crate) fn listening_owner(_port: u16) -> Option<PortOwner> {
    None
}
