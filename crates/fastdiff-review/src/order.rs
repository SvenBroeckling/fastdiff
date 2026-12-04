//! Reading orders and groups. Filled in below.

use serde::{Deserialize, Serialize};

use crate::Analysis;

/// A group of units that belong together: (file index, unit index) pairs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub title: String,
    pub units: Vec<(u32, u32)>,
    /// Imports, formatting, renames only.
    pub noise: bool,
}

pub fn groups(_a: &Analysis) -> Vec<Group> {
    Vec::new()
}
