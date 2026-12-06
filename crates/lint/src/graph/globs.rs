//! Ordered repository-relative globs: the last pattern that matches decides,
//! and a leading `!` re-includes what an earlier pattern matched.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

#[derive(Default)]
pub struct Globs {
    set: GlobSet,
    negated: Vec<bool>,
}

impl Globs {
    pub fn new(key: &str, patterns: &[String]) -> Result<Self, String> {
        let mut builder = GlobSetBuilder::new();
        let mut negated = Vec::with_capacity(patterns.len());

        for pattern in patterns {
            let (negate, glob) = pattern.strip_prefix('!').map_or((false, pattern.as_str()), |glob| (true, glob));
            let glob = GlobBuilder::new(glob.trim_start_matches("./"))
                .literal_separator(true)
                .build()
                .map_err(|error| format!("graph.{key}: invalid glob {pattern:?}: {error}"))?;

            builder.add(glob);
            negated.push(negate);
        }

        let set = builder.build().map_err(|error| format!("graph.{key}: {error}"))?;

        Ok(Self { set, negated })
    }

    pub fn matches(&self, rel: &str) -> bool {
        self.set.matches(rel).into_iter().max().is_some_and(|index| !self.negated[index])
    }
}

/// Package names, where an entry ending in `*` matches every name that starts
/// with the text before it.
pub fn names_match(names: &[String], name: &str) -> bool {
    names.iter().any(|entry| entry.strip_suffix('*').map_or(entry == name, |prefix| name.starts_with(prefix)))
}
