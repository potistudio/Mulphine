//! Light / dark appearance setting.

use serde::{Deserialize, Serialize};

/// Color scheme of the user interface.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemeMode {
	#[default]
	Light,
	Dark,
}

impl ThemeMode {
	/// Returns the other mode.
	pub fn toggle(self) -> Self {
		match self {
			Self::Light => Self::Dark,
			Self::Dark => Self::Light,
		}
	}

	/// Stable lowercase name, suitable for CSS attributes such as `data-theme`.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Light => "light",
			Self::Dark => "dark",
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn toggles_and_names() {
		assert_eq!(ThemeMode::default(), ThemeMode::Light);
		assert_eq!(ThemeMode::Light.toggle(), ThemeMode::Dark);
		assert_eq!(ThemeMode::Dark.toggle(), ThemeMode::Light);
		assert_eq!(ThemeMode::Light.as_str(), "light");
		assert_eq!(ThemeMode::Dark.as_str(), "dark");
	}
}
