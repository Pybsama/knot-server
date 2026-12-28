use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StateSource {
    LoadedOk { entries: usize, bytes: u64 },
    Missing,
    LegacyCleared,
    LoadErrorFallback { error: String },
}

pub(crate) struct LoadedState {
    pub state: knot::pipeline::state::IndexState,
    pub source: StateSource,
}

pub(crate) fn load_index_state_with_recovery(
    repo_path: &str,
    is_local: bool,
    configured_embed_model: &str,
    clean: bool,
) -> anyhow::Result<LoadedState> {
    let state_file = Path::new(repo_path).join(".knot").join("index_state.json");

    if is_local && crate::local_sync::clear_stale_index_state(repo_path) {
        return Ok(LoadedState {
            state: knot::pipeline::state::IndexState::default(),
            source: StateSource::LegacyCleared,
        });
    }

    if !state_file.exists() {
        return Ok(LoadedState {
            state: knot::pipeline::state::IndexState::default(),
            source: StateSource::Missing,
        });
    }

    let bytes = std::fs::metadata(&state_file).map(|m| m.len()).unwrap_or(0);

    match knot::pipeline::state::IndexState::load_for_indexer(
        repo_path,
        configured_embed_model,
        clean,
    ) {
        Ok(state) => {
            let entries = state.file_hashes.len();
            Ok(LoadedState {
                state,
                source: StateSource::LoadedOk { entries, bytes },
            })
        }
        Err(e) if is_local => {
            let _ = std::fs::remove_file(&state_file);
            Ok(LoadedState {
                state: knot::pipeline::state::IndexState::default(),
                source: StateSource::LoadErrorFallback {
                    error: format!("{e:#}"),
                },
            })
        }
        Err(e) => Err(e),
    }
}

/// How many files of each extension, in lower case, the saved state of the
/// repository at `repo_path` holds (issue #104), those without one left out.
/// `None` when there is no such file or it does not parse. It only reads:
/// [`load_index_state_with_recovery`] can delete the file, and knot takes a
/// corrupt one for an empty state.
pub(crate) fn indexed_extensions(repo_path: &str) -> Option<BTreeMap<String, u64>> {
    #[derive(serde::Deserialize)]
    struct SavedState {
        file_hashes: HashMap<String, serde::de::IgnoredAny>,
    }
    if !crate::state_dir::is_own(Path::new(repo_path)) {
        return None; // A link leads to the state of another (issue #105).
    }
    let state_file = Path::new(repo_path).join(".knot").join("index_state.json");
    let content = std::fs::read(state_file).ok()?;
    let state: SavedState = serde_json::from_slice(&content).ok()?;
    let mut counts = BTreeMap::new();
    for file in state.file_hashes.keys() {
        if let Some(extension) = Path::new(file).extension() {
            let extension = extension.to_string_lossy().to_lowercase();
            *counts.entry(extension).or_insert(0) += 1;
        }
    }
    Some(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_load_state_returns_loaded_ok_when_state_is_valid() {
        let dir = TempDir::new().unwrap();
        let repo_path = dir.path().to_str().unwrap();
        // Persist through knot's own `save` so the fixture always carries the
        // current schema version, rather than pinning a literal that breaks
        // every time knot bumps `CURRENT_STATE_VERSION`.
        let mut state = knot::pipeline::state::IndexState::default();
        state
            .file_hashes
            .insert("a.rs".to_string(), "h1".to_string());
        state
            .file_hashes
            .insert("b.rs".to_string(), "h2".to_string());
        state.save(repo_path).unwrap();

        let loaded =
            load_index_state_with_recovery(repo_path, true, "AllMiniLML6V2", false).unwrap();

        match loaded.source {
            StateSource::LoadedOk { entries, bytes } => {
                assert_eq!(entries, 2);
                assert!(bytes > 0);
            }
            other => panic!("expected LoadedOk, got {other:?}"),
        }
        assert_eq!(loaded.state.file_hashes.len(), 2);
    }

    /// Issue #104. The state is written by knot's own `save`, so that a knot
    /// that changes its format fails here.
    #[test]
    fn test_indexed_extensions_counts_the_files_of_the_saved_state() {
        let dir = TempDir::new().unwrap();
        let repo_path = dir.path().to_str().unwrap();
        assert_eq!(indexed_extensions(repo_path), None, "no state");

        let mut state = knot::pipeline::state::IndexState::default();
        state.save(repo_path).unwrap();
        assert_eq!(indexed_extensions(repo_path), Some(BTreeMap::new()));

        for file in [
            "src/A.java",
            "B.JAVA",
            "web/x.test.ts",
            "Dockerfile",
            ".env",
        ] {
            state.file_hashes.insert(file.into(), "h".into());
        }
        state.save(repo_path).unwrap();
        let expected = BTreeMap::from([("java".to_string(), 2), ("ts".to_string(), 1)]);
        assert_eq!(indexed_extensions(repo_path), Some(expected));
    }

    #[test]
    fn test_indexed_extensions_of_a_corrupt_state_are_unknown() {
        let dir = TempDir::new().unwrap();
        let state_file = dir.path().join(".knot").join("index_state.json");
        std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        for raw in [r#"{"version":7,"file_hashes":{"a.ts":"#, r#"{"version":7}"#] {
            std::fs::write(&state_file, raw).unwrap();
            assert_eq!(indexed_extensions(dir.path().to_str().unwrap()), None);
            assert_eq!(std::fs::read_to_string(&state_file).unwrap(), raw);
        }
    }

    /// Issue #105: a link leads to the state of another repository.
    #[cfg(unix)]
    #[test]
    fn test_indexed_extensions_does_not_follow_a_link() {
        let (dir, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut state = knot::pipeline::state::IndexState::default();
        state.file_hashes.insert("a.ts".into(), "h".into());
        state.save(other.path().to_str().unwrap()).unwrap();
        let link = dir.path().join(".knot");
        std::os::unix::fs::symlink(other.path().join(".knot"), link).unwrap();
        assert_eq!(indexed_extensions(dir.path().to_str().unwrap()), None);
    }

    #[test]
    fn test_load_state_returns_missing_when_state_absent() {
        let dir = TempDir::new().unwrap();
        let loaded = load_index_state_with_recovery(
            dir.path().to_str().unwrap(),
            true,
            "AllMiniLML6V2",
            false,
        )
        .unwrap();

        assert!(matches!(loaded.source, StateSource::Missing));
        assert!(loaded.state.file_hashes.is_empty());
    }

    #[test]
    fn test_load_state_returns_legacy_cleared_for_local_repo_with_v0_state() {
        let dir = TempDir::new().unwrap();
        let knot_dir = dir.path().join(".knot");
        std::fs::create_dir_all(&knot_dir).unwrap();
        let raw = r#"{"file_hashes":{"a.rs":"h1"}}"#;
        std::fs::write(knot_dir.join("index_state.json"), raw).unwrap();

        let loaded = load_index_state_with_recovery(
            dir.path().to_str().unwrap(),
            true,
            "AllMiniLML6V2",
            false,
        )
        .unwrap();

        assert!(matches!(loaded.source, StateSource::LegacyCleared));
        assert!(loaded.state.file_hashes.is_empty());
        assert!(
            !knot_dir.join("index_state.json").exists(),
            "The legacy file was deleted"
        );
    }

    /// knot 1.19.0 (knot#70) loads a corrupt state file as an empty state, so
    /// the run indexes every file, for local and remote repositories alike.
    /// A remote repository used to fail every job until it was re-registered.
    #[test]
    fn test_load_state_indexes_every_file_when_json_is_corrupt() {
        for is_local in [true, false] {
            let dir = TempDir::new().unwrap();
            let knot_dir = dir.path().join(".knot");
            std::fs::create_dir_all(&knot_dir).unwrap();
            let raw = r#"{"version":4,"file_hashes":NOT_VALID_JSON}"#;
            std::fs::write(knot_dir.join("index_state.json"), raw).unwrap();

            let loaded = load_index_state_with_recovery(
                dir.path().to_str().unwrap(),
                is_local,
                "AllMiniLML6V2",
                false,
            )
            .unwrap_or_else(|e| panic!("is_local={is_local}: {e:#}"));

            assert!(
                matches!(loaded.source, StateSource::LoadedOk { entries: 0, .. }),
                "is_local={is_local}: {:?}",
                loaded.source
            );
            assert!(loaded.state.file_hashes.is_empty());
        }
    }

    #[test]
    fn test_load_state_for_remote_repo_propagates_errors() {
        let dir = TempDir::new().unwrap();
        let knot_dir = dir.path().join(".knot");
        std::fs::create_dir_all(&knot_dir).unwrap();
        let raw = r#"{"version":1,"file_hashes":{}}"#;
        std::fs::write(knot_dir.join("index_state.json"), raw).unwrap();

        let result = load_index_state_with_recovery(
            dir.path().to_str().unwrap(),
            false,
            "AllMiniLML6V2",
            false,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_model_mismatch_on_local_repo_falls_back_to_full_reindex() {
        // A state file persisted under model A, loaded under model B: for a
        // local repo the `LoadErrorFallback` branch deletes the stale state
        // and re-indexes fully — exactly the right recovery for a model
        // switch on a local repo (decided in S1 of the plan).
        let dir = TempDir::new().unwrap();
        let repo_path = dir.path().to_str().unwrap();
        let mut state = knot::pipeline::state::IndexState {
            embed_model: Some("AllMiniLML6V2".to_string()),
            ..Default::default()
        };
        state
            .file_hashes
            .insert("a.rs".to_string(), "h1".to_string());
        state.save(repo_path).unwrap();

        let loaded =
            load_index_state_with_recovery(repo_path, true, "BGEBaseENV15", false).unwrap();

        match loaded.source {
            StateSource::LoadErrorFallback { error } => {
                assert!(error.contains("AllMiniLML6V2"), "{error}");
                assert!(error.contains("BGEBaseENV15"), "{error}");
            }
            other => panic!("expected LoadErrorFallback, got {other:?}"),
        }
        assert!(loaded.state.file_hashes.is_empty());
        assert!(
            !Path::new(repo_path)
                .join(".knot")
                .join("index_state.json")
                .exists(),
            "the stale state was deleted so the next run re-indexes cleanly"
        );
    }

    #[test]
    fn test_model_mismatch_on_remote_repo_fails_the_job() {
        // For a remote repo there is no recovery: the model mismatch must
        // fail the job with an actionable error instead of silently mixing
        // vectors from two models.
        let dir = TempDir::new().unwrap();
        let repo_path = dir.path().to_str().unwrap();
        let state = knot::pipeline::state::IndexState {
            embed_model: Some("AllMiniLML6V2".to_string()),
            ..Default::default()
        };
        state.save(repo_path).unwrap();
        let result = load_index_state_with_recovery(repo_path, false, "BGEBaseENV15", false);

        let err = match result {
            Ok(loaded) => panic!("expected Err, got {:?}", loaded.source),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("AllMiniLML6V2"), "{err}");
        assert!(err.contains("BGEBaseENV15"), "{err}");
    }

    #[test]
    fn test_matching_model_loads_ok() {
        // Same model + `clean = false`: the normal incremental path must be
        // untouched by the new guard.
        let dir = TempDir::new().unwrap();
        let repo_path = dir.path().to_str().unwrap();
        let mut state = knot::pipeline::state::IndexState {
            embed_model: Some("AllMiniLML6V2".to_string()),
            ..Default::default()
        };
        state
            .file_hashes
            .insert("a.rs".to_string(), "h1".to_string());
        state.save(repo_path).unwrap();

        let loaded =
            load_index_state_with_recovery(repo_path, true, "AllMiniLML6V2", false).unwrap();

        match loaded.source {
            StateSource::LoadedOk { entries, .. } => assert_eq!(entries, 1),
            other => panic!("expected LoadedOk, got {other:?}"),
        }
    }

    #[test]
    fn test_model_mismatch_with_clean_true_loads_ok() {
        // `clean = true` means a deliberate full re-index: the persisted
        // model is allowed to differ.
        let dir = TempDir::new().unwrap();
        let repo_path = dir.path().to_str().unwrap();
        let mut state = knot::pipeline::state::IndexState {
            embed_model: Some("AllMiniLML6V2".to_string()),
            ..Default::default()
        };
        state
            .file_hashes
            .insert("a.rs".to_string(), "h1".to_string());
        state.save(repo_path).unwrap();

        let loaded = load_index_state_with_recovery(repo_path, true, "BGEBaseENV15", true).unwrap();

        match loaded.source {
            StateSource::LoadedOk { entries, .. } => assert_eq!(entries, 1),
            other => panic!("expected LoadedOk, got {other:?}"),
        }
    }
}
