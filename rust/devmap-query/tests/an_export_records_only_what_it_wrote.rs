//! The sidecar beside a store says which files that store wrote. `devmap manifest --db
//! <another store>` writes to the same paths and takes no lock, so its files can land
//! at any moment of an export, and the sidecar must not name them.

use std::fs;
use std::path::PathBuf;

use devmap_query::artifacts::{ArtifactHooks, ArtifactStamp, NoopArtifactHooks};

fn workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devmap-records-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// A store of one small tree, and where its exports go.
struct Exporter {
    dir: PathBuf,
    db: PathBuf,
    store: devmap_store::Store,
}

const ROLES: [&str; 3] = ["repo_map", "code_graph", "compact_graph"];

impl Exporter {
    fn new(tag: &str) -> Self {
        let dir = workspace(tag).canonicalize().expect("canonical temp dir");
        let source = "def helper(x):\n    return x + 1\n";
        fs::write(dir.join("lib.py"), source).unwrap();
        let db = dir.join("devmap-test.sqlite");
        let store = devmap_store::Store::open(&db).unwrap();
        let extractions = vec![devmap_extract::extract_file("lib.py", source)];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolved = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolved);
        store
            .save_generation_with_metadata(
                &extractions,
                &resolved,
                &analysis,
                devmap_store::GenerationWriteOpts {
                    repo_root: Some(dir.to_string_lossy().into_owned()),
                    ..Default::default()
                },
                "unavailable",
            )
            .unwrap();
        Self { dir, db, store }
    }

    fn output(&self, role: &str) -> PathBuf {
        self.dir.join(format!("out/{role}.json"))
    }

    fn sidecar(&self) -> PathBuf {
        devmap_query::artifact_stamp_path(&self.db)
    }

    fn export(&self, hooks: &mut dyn ArtifactHooks) -> ArtifactStamp {
        let [map, graph, compact] = ROLES.map(|role| self.output(role));
        devmap_query::write_consumer_artifacts(
            &self.store,
            devmap_query::ConsumerArtifactRequest {
                path: &self.dir,
                db: &self.db,
                output: &map,
                graph_output: &graph,
                compact_graph_output: Some(&compact),
                include_code_graph: true,
                force: false,
                supplied_stamps: None,
                inventory: devmap_query::freshness::InventoryLimits::default(),
                guides: devmap_query::GuideRefreshMode::None,
                cancel: None,
                build_cancel: None,
            },
            hooks,
        )
        .expect("export");
        ArtifactStamp::read(&self.sidecar()).expect("the export leaves a sidecar")
    }
}

/// Another store's export, landing on `target` after this one wrote it and before it
/// recorded what it wrote.
struct LandsBetween {
    target: PathBuf,
    landed: bool,
}

impl ArtifactHooks for LandsBetween {
    fn run_phase(
        &mut self,
        label: &str,
        work: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if label == "artifacts:stamp_write" {
            // As an export does it: a new file, renamed over the old one.
            let staged = self.target.with_extension("foreign");
            fs::write(
                &staged,
                br#"{"map_engine":"devmap-rust","meta":{"map_engine":"devmap-rust"},"files":["forged"]}"#,
            )?;
            fs::rename(&staged, &self.target)?;
            self.landed = true;
        }
        work()
    }
}

/// `devmap manifest --db <another store>` writes to the same paths and takes no lock.
/// The sidecar beside this store says which files this store wrote, and a reader that
/// decides by them believes it, so a file this store did not write must not be in it.
#[test]
fn an_export_landing_before_the_record_is_not_recorded_as_ours() {
    for target in ROLES {
        // Written for the first time; and found unchanged, which writes nothing.
        for again in [false, true] {
            let exporter = Exporter::new(&format!("lands-{target}-{again}"));
            if again {
                let stamp = exporter.export(&mut NoopArtifactHooks);
                for role in ROLES {
                    assert!(
                        stamp.record(role).unwrap().still_describes_disk(),
                        "control: {role} is ours"
                    );
                }
                fs::remove_file(exporter.sidecar()).unwrap();
            }
            let mut hooks = LandsBetween {
                target: exporter.output(target),
                landed: false,
            };
            let stamp = exporter.export(&mut hooks);
            assert!(hooks.landed, "the other export never ran");
            for role in ROLES {
                let record = stamp.record(role).expect("every output has a record");
                assert_eq!(
                    record.still_describes_disk(),
                    role != target,
                    "{role}, after another store's file landed on {target} (again: {again})"
                );
            }

            // And the next export puts it right.
            let stamp = exporter.export(&mut NoopArtifactHooks);
            for role in ROLES {
                assert!(
                    stamp.record(role).unwrap().still_describes_disk(),
                    "{role} after exporting again"
                );
            }
            let dir = exporter.dir.clone();
            drop(exporter);
            let _ = fs::remove_dir_all(dir);
        }
    }
}
