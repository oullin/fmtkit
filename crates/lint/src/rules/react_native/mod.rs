//! fmtkit's `react-native/*` rules, ported from `eslint-plugin-react-native`.
//! Every rule is off unless `[lint.rules]` enables it.

mod no_color_literals;

use super::Factory;

/// Every rule, by full name.
pub const RULES: &[(&str, Factory)] = &[(no_color_literals::NAME, no_color_literals::build)];
