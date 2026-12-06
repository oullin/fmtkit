//! The project-graph pass: on whole-repository runs with the script lane
//! selected and `[graph] enabled`, one walk over every script module after the
//! lanes finish, so it reads what format mode wrote.

use std::collections::HashMap;
use std::path::Path;

use fmtkit_config::Config;
use fmtkit_core::{Diagnostic, FileOutcome, Lane, Lang};
use fmtkit_discover::Scope;
use fmtkit_lint::graph::{Graph, GraphError};

/// The configured pass, when this run takes one.
pub fn prepare(config: &Config, scope: &Scope, lanes: &[Lane]) -> Result<Option<Graph>, GraphError> {
    let whole = scope.all && scope.paths.is_empty() && lanes.contains(&Lane::Ts);

    if !config.graph.enabled || !whole {
        return Ok(None);
    }

    Graph::new(&config.graph).map(Some)
}

/// Run the pass and add its findings to the outcomes of their files.
pub fn run(graph: Option<&Graph>, root: &Path, pool: &rayon::ThreadPool, files: &mut Vec<FileOutcome>) {
    if let Some(graph) = graph {
        merge(files, pool.install(|| graph.analyse(root)));
    }
}

fn merge(files: &mut Vec<FileOutcome>, diagnostics: Vec<Diagnostic>) {
    let mut at: HashMap<String, usize> = files.iter().enumerate().map(|(index, outcome)| (outcome.file.clone(), index)).collect();

    for diagnostic in diagnostics {
        if let Some(&index) = at.get(&diagnostic.file) {
            files[index].lint.push(diagnostic);
        } else {
            let lang = Lang::from_path(Path::new(&diagnostic.file));
            let file = diagnostic.file.clone();

            at.insert(file.clone(), files.len());
            files.push(FileOutcome { lint: vec![diagnostic], ..FileOutcome::new(file, lang) });
        }
    }
}

#[cfg(test)]
mod tests {
    use fmtkit_core::Severity;

    use super::*;

    fn finding(file: &str) -> Diagnostic {
        Diagnostic { rule: "graph/unused-file".into(), file: file.into(), line: 0, column: 0, message: "m".into(), severity: Severity::Error }
    }

    #[test]
    fn findings_join_the_outcome_of_their_file() {
        let mut files = vec![FileOutcome::new("a.ts", Some(Lang::Ts))];

        merge(&mut files, vec![finding("a.ts"), finding("package.json"), finding("package.json")]);

        assert_eq!(files.len(), 2);
        assert_eq!(files[0].lint.len(), 1);
        assert_eq!((files[1].file.as_str(), files[1].lint.len(), files[1].lang), ("package.json", 2, None));
    }

    #[test]
    fn runs_only_on_whole_repository_script_runs_when_enabled() {
        let mut config = Config::default();
        let all = Scope { all: true, ..Scope::default() };

        assert!(prepare(&config, &all, &[Lane::Ts]).unwrap().is_none());

        config.graph.enabled = true;

        assert!(prepare(&config, &all, &[Lane::Ts]).unwrap().is_some());
        assert!(prepare(&config, &all, &[Lane::Go]).unwrap().is_none());
        assert!(prepare(&config, &Scope::default(), &[Lane::Ts]).unwrap().is_none());

        config.graph.entry = vec!["src/[".into()];

        assert!(prepare(&config, &all, &[Lane::Ts]).is_err_and(|error| error.to_string().contains("graph.entry")));
    }
}
