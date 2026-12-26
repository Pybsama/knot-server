//! The gauges `/metrics` exports for each repository. The Prometheus exporter
//! has no way to drop a series, so a deleted repository kept its own for ever,
//! with an "age of last index" that only grew (issue #95). They are kept here
//! instead, and those of a repository no longer registered are dropped.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Mutex, MutexGuard, PoisonError};

use knot::pipeline::progress::IndexingProgress;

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

pub struct RepoGauges {
    series: Mutex<BTreeMap<Series, f64>>,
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

    pub fn set_progress(&self, repo_id: &str, stage: &str, snap: &IndexingProgress) {
        let mut series = self.lock();
        for (name, value) in [
            (PERCENT_COMPLETE, snap.percent_complete as f64),
            (STAGE_PERCENT, snap.stage_percent as f64),
        ] {
            series.insert(of(name, repo_id, Some(stage)), value);
        }
        for (name, value) in [
            (PARSED_FILES, snap.parsed_files as f64),
            (TOTAL_FILES, snap.total_files as f64),
            (ENTITIES_INGESTED, snap.entities_ingested as f64),
            (TOTAL_ENTITIES, snap.total_entities as f64),
            (RELATIONSHIPS_CREATED, snap.relationships_created as f64),
            (TOTAL_RELATIONSHIPS, snap.total_relationships as f64),
        ] {
            series.insert(of(name, repo_id, None), value);
        }
    }

    pub fn set_last_success(&self, repo_id: &str, unix_seconds: f64) {
        self.lock()
            .insert(of(LAST_SUCCESS, repo_id, None), unix_seconds);
    }

    /// Drop the series of `repo_id`, deleted on this node: registered again
    /// under the same id, it starts without them.
    pub fn forget(&self, repo_id: &str) {
        self.lock().retain(|series, _| series.repo_id != repo_id);
    }

    /// The series in the Prometheus text format, once those of the
    /// repositories that are not `registered` are dropped: another node may
    /// have deleted them, or a job have outlived the delete.
    pub fn render(&self, registered: impl Fn(&str) -> bool) -> String {
        let mut all = self.lock();
        all.retain(|series, _| registered(&series.repo_id));
        let mut text = String::new();
        let mut last = "";
        for (series, value) in all.iter() {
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
            let _ = writeln!(text, "}} {value}");
        }
        text
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<Series, f64>> {
        self.series.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn of(name: &'static str, repo_id: &str, stage: Option<&str>) -> Series {
    Series {
        name,
        repo_id: repo_id.to_string(),
        stage: stage.map(str::to_string),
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

    fn gauges_of(repos: &[&str]) -> RepoGauges {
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
        let text = gauges_of(&["app", "lib"]).render(|_| true);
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
        let gauges = gauges_of(&["gone", "kept"]);
        let text = gauges.render(|id| id != "gone");
        assert!(!text.contains("gone"), "{text}");
        assert!(text.contains("repo_id=\"kept\""), "{text}");
        assert!(!gauges.render(|_| true).contains("gone"));

        gauges.forget("kept");
        assert_eq!(gauges.render(|_| true), "");
    }

    #[test]
    fn test_label_values_are_escaped() {
        assert_eq!(escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }
}
