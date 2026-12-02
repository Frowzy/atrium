//! USB 2.0 hubs (USB 2.0 chapter 11): the hub descriptor, port status, the
//! class requests, and where a device sits in the tree (xHCI route strings
//! and transaction translators, xHCI 1.2 §4.5.2, §6.2.2, §8.9).
//!
//! A USB 3 hub is two hubs in one package: its USB 2 half shows up on the
//! controller's USB 2 port as an ordinary high-speed hub, and that's the half
//! this drives, so USB 3 devices behind it run at high speed.

use crate::ctx::{FULL_SPEED, HIGH_SPEED, LOW_SPEED};
use crate::setup::Setup;

pub const DESC_HUB: u8 = 0x29;
pub const DESC_SUPERSPEED_HUB: u8 = 0x2A;

// Port features (§11.24.2, Table 11-17).
pub const PORT_RESET: u16 = 4;
pub const PORT_POWER: u16 = 8;
pub const C_PORT_CONNECTION: u16 = 16;
pub const C_PORT_ENABLE: u16 = 17;
pub const C_PORT_SUSPEND: u16 = 18;
pub const C_PORT_OVER_CURRENT: u16 = 19;
pub const C_PORT_RESET: u16 = 20;

/// How deep hubs may go: the route string has room for five tiers.
pub const MAX_TIERS: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HubDescriptor {
    pub ports: u8,
    /// TT think time, in units of 8 full-speed bit times minus one (0-3),
    /// as the xHCI slot context wants it.
    pub think_time: u8,
    /// Time from powering a port until it's usable, in milliseconds.
    pub power_on_ms: u32,
}

pub fn descriptor(b: &[u8]) -> Option<HubDescriptor> {
    if b.len() < 7 || b[1] != DESC_HUB || (b[0] as usize) < 7 {
        return None;
    }
    let characteristics = u16::from_le_bytes([b[3], b[4]]);
    Some(HubDescriptor { ports: b[2], think_time: ((characteristics >> 5) & 3) as u8, power_on_ms: b[5] as u32 * 2 })
}

/// GET_STATUS for a port: wPortStatus and wPortChange (§11.24.2.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortStatus {
    pub status: u16,
    pub change: u16,
}

impl PortStatus {
    pub fn parse(b: &[u8]) -> Option<PortStatus> {
        if b.len() < 4 {
            return None;
        }
        Some(PortStatus { status: u16::from_le_bytes([b[0], b[1]]), change: u16::from_le_bytes([b[2], b[3]]) })
    }
    pub fn connected(&self) -> bool {
        self.status & 1 != 0
    }
    pub fn enabled(&self) -> bool {
        self.status & 1 << 1 != 0
    }
    pub fn resetting(&self) -> bool {
        self.status & 1 << 4 != 0
    }
    pub fn reset_done(&self) -> bool {
        self.change & 1 << 4 != 0
    }
    /// The attached device's speed, as an xHCI speed ID.
    pub fn speed(&self) -> u8 {
        if self.status & 1 << 9 != 0 {
            LOW_SPEED
        } else if self.status & 1 << 10 != 0 {
            HIGH_SPEED
        } else {
            FULL_SPEED
        }
    }
    /// The change features to clear for the changes reported.
    pub fn changes_to_clear(&self) -> impl Iterator<Item = u16> + '_ {
        [(0, C_PORT_CONNECTION), (1, C_PORT_ENABLE), (2, C_PORT_SUSPEND), (3, C_PORT_OVER_CURRENT), (4, C_PORT_RESET)]
            .into_iter()
            .filter(|(bit, _)| self.change & 1 << bit != 0)
            .map(|(_, f)| f)
    }
}

/// The status-change bitmap from the hub's interrupt endpoint: bit 0 is the
/// hub itself, bit n is port n.
pub fn changed_ports(bitmap: &[u8], ports: u8) -> impl Iterator<Item = u8> + '_ {
    (1..=ports).filter(move |p| bitmap.get(*p as usize / 8).is_some_and(|b| b >> (p % 8) & 1 != 0))
}

impl Setup {
    pub fn hub_get_descriptor(length: u16) -> Setup {
        Setup { request_type: 0xA0, request: 6, value: (DESC_HUB as u16) << 8, index: 0, length }
    }
    pub fn hub_port_status(port: u8) -> Setup {
        Setup { request_type: 0xA3, request: 0, value: 0, index: port as u16, length: 4 }
    }
    pub fn hub_set_port_feature(port: u8, feature: u16) -> Setup {
        Setup { request_type: 0x23, request: 3, value: feature, index: port as u16, length: 0 }
    }
    pub fn hub_clear_port_feature(port: u8, feature: u16) -> Setup {
        Setup { request_type: 0x23, request: 1, value: feature, index: port as u16, length: 0 }
    }
    /// GET_STATUS for the hub itself: wHubStatus and wHubChange.
    pub fn hub_status() -> Setup {
        Setup { request_type: 0xA0, request: 0, value: 0, index: 0, length: 4 }
    }
    /// CLEAR_FEATURE on the hub: C_HUB_LOCAL_POWER (0) or C_HUB_OVER_CURRENT (1).
    pub fn hub_clear_feature(feature: u16) -> Setup {
        Setup { request_type: 0x20, request: 1, value: feature, index: 0, length: 0 }
    }
}

/// Where a device is: its root port, the hub ports on the way (the route
/// string, one nibble per tier), and for a low/full-speed device behind a
/// high-speed hub, that hub's translator (its slot and port).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Location {
    pub root_port: u8,
    pub route: u32,
    /// Hubs between the root port and the device.
    pub tier: u8,
    pub tt: Option<(u8, u8)>,
}

impl Location {
    pub fn root(port: u8) -> Location {
        Location { root_port: port, ..Location::default() }
    }

    /// The device on `port` of the hub at `self` (slot `hub_slot`, running
    /// at `hub_speed`), itself at `speed`. None if the tree is too deep or
    /// the port can't be named in a route string.
    pub fn child(&self, hub_slot: u8, hub_speed: u8, port: u8, speed: u8) -> Option<Location> {
        if self.tier >= MAX_TIERS || port == 0 || port > 15 {
            return None;
        }
        let slow = speed == LOW_SPEED || speed == FULL_SPEED;
        let tt = match (slow, hub_speed == HIGH_SPEED) {
            (false, _) => None,
            (true, true) => Some((hub_slot, port)),
            (true, false) => self.tt,
        };
        Some(Location { root_port: self.root_port, route: self.route | (port as u32) << (4 * self.tier), tier: self.tier + 1, tt })
    }

    /// "3" for a root port, "3.1.4" behind hubs.
    pub fn write_name(&self, out: &mut impl core::fmt::Write) -> core::fmt::Result {
        write!(out, "{}", self.root_port)?;
        for t in 0..self.tier {
            write!(out, ".{}", self.route >> (4 * t) & 0xF)?;
        }
        Ok(())
    }
}

impl core::fmt::Display for Location {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        self.write_name(f)
    }
}
