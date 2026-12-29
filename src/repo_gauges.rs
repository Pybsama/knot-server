//! The gauges `/metrics` exports for each repository. The Prometheus exporter
//! has no way to drop a series, so a deleted repository kept its own for ever,
//! with an "age of last index" that only grew (issue #95). They are kept here
//! instead, and those of a repository no longer registered, or registered
//! anew under the same id (issue #115), are dropped.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::{Mutex, MutexGuard, PoisonError};

use knot::pipeline::progress::IndexingProgress;

use crate::models::RepoEntry;

const PERCENT_COMPLETE: &str = "knot_indexing_percent_complete";
const STAGE_PERCENT: &str = "knot_indexing_stage_percent";
const PARSED_FILES: &str = "knot_indexing_parsed_files";
const TOTAL_FILES: &str = "knot_indexing_total_files";
const ENTITIES_INGESTED: &str = "knot_indexing_entities_ingested";
const TOTAL_ENTITIES: &str = "knot_indexing_total_entities";
const RELATIONSHIPS_CREATED: &str = "knot_indexing_relationships_created";
const TOTAL_RELATIONSHIPS: &str = "knot_indexing_total_relationships";
const LAST_SUCCESS: &str = "knot_indexing_last_success_timestamp_seconds";

fn help(name: &str) -> &'static str {
    match name {
        PERCENT_COMPLETE => "Indexing progress as a percentage (0-100)",
        STAGE_PERCENT => "Progress of the current indexing stage as a percentage (0-100)",
        PARSED_FILES => "Number of files parsed during current indexing run",
        TOTAL_FILES => "Total number of files to parse during current indexing run",
        ENTITIES_INGESTED => "Number of entities ingested during current indexing run",
        TOTAL_ENTITIES => "Number of entities to ingest during current indexing run",
        RELATIONSHIPS_CREATED => "Number of relationships created during current indexing run",
        TOTAL_RELATIONSHIPS => "Number of relationships to create during current indexing run",
        _ => "Unix timestamp of the last successful indexing completion",
    }
}

/// Ordered by name first: the series of a gauge are exported together.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Series {
    name: &'static str,
    repo_id: String,
    stage: Option<String>,
}

struct Sample {
    /// The [`RepoEntry::registration`] it was taken for.
    registration: Option<u64>,
    value: f64,
}

pub struct RepoGauges {
    series: Mutex<BTreeMap<Series, Sample>>,
}

/// Those of this process, as the `metrics` crate keeps the others.
pub fn global() -> &'static RepoGauges {
    static GAUGES: RepoGauges = RepoGauges::new();
    &GAUGES
}

impl RepoGauges {
    const fn new() -> Self {
        Self {
            series: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn set_progress(&self, repo: &RepoEntry, stage: &str, snap: &IndexingProgress) {
        let mut series = self.lock();
        for (name, value) in [
            (PERCENT_COMPLETE, snap.percent_complete as f64),
            (STAGE_PERCENT, snap.stage_percent as f64),
        ] {
            series.insert(of(name, repo, Some(stage)), sample(repo, value));
        }
        for (name, value) in [
            (PARSED_FILES, snap.parsed_files as f64),
            (TOTAL_FILES, snap.total_files as f64),
            (ENTITIES_INGESTED, snap.entities_ingested as f64),
            (TOTAL_ENTITIES, snap.total_entities as f64),
            (RELATIONSHIPS_CREATED, snap.relationships_created as f64),
            (TOTAL_RELATIONSHIPS, snap.total_relationships as f64),
        ] {
            series.insert(of(name, repo, None), sample(repo, value));
        }
    }

    pub fn set_last_success(&self, repo: &RepoEntry, unix_seconds: f64) {
        self.lock()
            .insert(of(LAST_SUCCESS, repo, None), sample(repo, unix_seconds));
    }

    /// Drop the series of `repo_id`, deleted on this node: registered again
    /// under the same id, it starts without them.
    pub fn forget(&self, repo_id: &str) {
        self.lock().retain(|series, _| series.repo_id != repo_id);
    }

    /// The series in the Prometheus text format, once those that are not of
    /// `repos`, the registered ones, are dropped: another node may have
    /// deleted a repository, and registered it again since, or a job have
    /// outlived the delete. A registration that is not recorded may be any.
    pub fn render(&self, repos: &[RepoEntry]) -> String {
        let registrations: HashMap<&str, Option<u64>> = repos
            .iter()
            .map(|repo| (repo.id.as_str(), repo.registration))
            .collect();
        let mut all = self.lock();
        all.retain(|series, sample| {
            registrations
                .get(series.repo_id.as_str())
                .is_some_and(|current| current.is_none() || *current == sample.registration)
        });
        let mut text = String::new();
        let mut last = "";
        for (series, sample) in all.iter() {
            let Series {
                name,
                repo_id,
                stage,
            } = series;
            if *name != last {
                let _ = writeln!(text, "# HELP {name} {}\n# TYPE {name} gauge", help(name));
                last = name;
            }
            let _ = write!(text, "{name}{{repo_id=\"{}\"", escape(repo_id));
            if let Some(stage) = stage {
                let _ = write!(text, ",stage=\"{}\"", escape(stage));
            }
            let _ = writeln!(text, "}} {}", sample.value);
        }
        text
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<Series, Sample>> {
        self.series.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn of(name: &'static str, repo: &RepoEntry, stage: Option<&str>) -> Series {
    Series {
        name,
        repo_id: repo.id.clone(),
        stage: stage.map(str::to_string),
    }
}

fn sample(repo: &RepoEntry, value: f64) -> Sample {
    Sample {
        registration: repo.registration,
        value,
    }
}

/// A label value as the text format wants it.
fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::RepoStatus;

    fn registered(id: &str, registration: Option<u64>) -> RepoEntry {
        let dir = std::path::Path::new("/ws").join(id);
        RepoEntry {
            registration,
            ..crate::handlers::tests_common::make_test_repo(id, &dir, RepoStatus::Indexed)
        }
    }

    fn gauges_of(repos: &[RepoEntry]) -> RepoGauges {
        let gauges = RepoGauges::new();
        let snap = IndexingProgress {
            percent_complete: 95.0,
            stage_percent: 68.5,
            total_entities: 1573,
            relationships_created: 1540,
            total_relationships: 2261,
            ..Default::default()
        };
        for repo in repos {
            gauges.set_progress(repo, "parsing", &IndexingProgress::default());
            gauges.set_progress(repo, "resolving_references", &snap);
            gauges.set_last_success(repo, 1_766_743_200.0);
        }
        gauges
    }

    /// Issue #45: the stage's own percentage and the relationship counters
    /// are exported next to the overall percentage. Each gauge is described
    /// once, before its series.
    #[test]
    fn test_render_exports_every_gauge() {
        let repos = ["app", "lib"].map(|id| registered(id, Some(1)));
        let text = gauges_of(&repos).render(&repos);
        for line in [
            "knot_indexing_percent_complete{repo_id=\"app\",stage=\"parsing\"} 0",
            "knot_indexing_percent_complete{repo_id=\"app\",stage=\"resolving_references\"} 95",
            "knot_indexing_stage_percent{repo_id=\"lib\",stage=\"resolving_references\"} 68.5",
            "knot_indexing_parsed_files{repo_id=\"app\"} 0",
            "knot_indexing_total_files{repo_id=\"app\"} 0",
            "knot_indexing_entities_ingested{repo_id=\"app\"} 0",
            "knot_indexing_total_entities{repo_id=\"app\"} 1573",
            "knot_indexing_relationships_created{repo_id=\"app\"} 1540",
            "knot_indexing_total_relationships{repo_id=\"app\"} 2261",
            "knot_indexing_last_success_timestamp_seconds{repo_id=\"lib\"} 1766743200",
        ] {
            assert!(text.lines().any(|l| l == line), "{line} not in:\n{text}");
        }
        assert_eq!(text.matches("# TYPE ").count(), 9);
        assert_eq!(text.matches("# HELP ").count(), 9);
        assert_eq!(text.matches(help("")).count(), 1, "one is the fallback");
    }

    /// Issue #95: a repository that is not registered exports nothing, and
    /// one registered again does not get its old gauges back.
    #[test]
    fn test_a_deleted_repository_leaves_no_series() {
        let repos = ["gone", "kept"].map(|id| registered(id, None));
        let gauges = gauges_of(&repos);
        let text = gauges.render(&repos[1..]);
        assert!(!text.contains("gone"), "{text}");
        assert!(text.contains("repo_id=\"kept\""), "{text}");
        assert!(!gauges.render(&repos).contains("gone"));

        gauges.forget("kept");
        assert_eq!(gauges.render(&repos), "");
    }

    /// Issue #115: a repository another node has deleted and registered again
    /// exports nothing until a job of this node, which then does not bring
    /// back the stages of the old registration. The registration of an entry
    /// that an older node has rewritten is unknown, and drops nothing.
    #[test]
    fn test_a_new_registration_does_not_inherit_the_series() {
        for old in [None, Some(1)] {
            let gauges = gauges_of(&[registered("app", old)]);
            let rewritten = [registered("app", None)];
            assert_eq!(gauges.render(&rewritten).matches("app").count(), 11);

            let new = registered("app", Some(2));
            gauges.set_last_success(&new, 1_766_750_000.0);
            let text = gauges.render(std::slice::from_ref(&new));
            assert_eq!(text.matches("app").count(), 1, "{text}");
            assert!(text.contains("} 1766750000"), "{text}");
        }
    }

    #[test]
    fn test_label_values_are_escaped() {
        assert_eq!(escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }
}
