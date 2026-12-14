//! Streaming diff, pagination coverage metadata, and explicit merge parent selection.

use std::path::Path;
use std::process::Command;

use dc_regress::change::{
    changes_between, changes_between_paged, changes_for_commit_with_parent, ChangePage,
    ChangeRefusal, MergeParent,
};

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
}

#[test]
fn streams_20mib_diff_without_4mib_refusal_and_reports_exact_coverage() {
    let tmp = std::env::temp_dir().join(format!("dc-regress-stream-20mib-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    init_repo(&tmp);

    std::fs::write(tmp.join("seed.txt"), "seed\n").unwrap();
    git(&tmp, &["add", "."]);
    git(&tmp, &["commit", "-m", "base"]);
    let base = git(&tmp, &["rev-parse", "HEAD"]);

    // Write 10 files of ~2.1 MiB each (>20 MiB total diff payload).
    let line = format!("{}\n", "x".repeat(1023));
    let blob = line.repeat(2100); // ~2.15 MiB per file
    for i in 0..10 {
        std::fs::write(tmp.join(format!("big_{i:02}.txt")), &blob).unwrap();
    }
    git(&tmp, &["add", "."]);
    git(&tmp, &["commit", "-m", "add 21 MiB"]);
    let head = git(&tmp, &["rev-parse", "HEAD"]);

    let set = changes_between(&tmp, &base, &head).expect("20+ MiB diff must stream cleanly");
    assert!(!set.capped);
    assert_eq!(set.files.len(), 10);
    assert_eq!(set.coverage.total_files, 10);
    assert_eq!(set.coverage.included_files, 10);
    assert_eq!(set.coverage.truncated_files, 0);
    assert!(!set.coverage.has_more);
    for file in &set.files {
        assert_eq!(file.ranges.len(), 1);
        assert_eq!(file.ranges[0].start_line, 1);
        assert_eq!(file.ranges[0].end_line, 2100);
    }

    // Verify pagination over the same range.
    let page1 = changes_between_paged(
        &tmp,
        &base,
        &head,
        ChangePage {
            offset: 0,
            limit: 4,
        },
    )
    .expect("page 1");
    assert!(page1.capped);
    assert_eq!(page1.files.len(), 4);
    assert_eq!(page1.coverage.total_files, 10);
    assert_eq!(page1.coverage.included_files, 4);
    assert_eq!(page1.coverage.truncated_files, 6);
    assert!(page1.coverage.has_more);

    let page3 = changes_between_paged(
        &tmp,
        &base,
        &head,
        ChangePage {
            offset: 8,
            limit: 4,
        },
    )
    .expect("page 3");
    assert!(page3.capped);
    assert_eq!(page3.files.len(), 2);
    assert_eq!(page3.coverage.total_files, 10);
    assert_eq!(page3.coverage.included_files, 2);
    assert_eq!(page3.coverage.truncated_files, 8);
    assert!(!page3.coverage.has_more);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn merge_commit_requires_explicit_parent_selection() {
    let tmp = std::env::temp_dir().join(format!("dc-regress-merge-parent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    init_repo(&tmp);

    std::fs::write(tmp.join("base.txt"), "base\n").unwrap();
    git(&tmp, &["add", "."]);
    git(&tmp, &["commit", "-m", "base"]);

    git(&tmp, &["checkout", "-b", "feature"]);
    std::fs::write(tmp.join("feat.txt"), "feature line\n").unwrap();
    git(&tmp, &["add", "."]);
    git(&tmp, &["commit", "-m", "feature"]);

    git(&tmp, &["checkout", "main"]);
    std::fs::write(tmp.join("main.txt"), "main line\n").unwrap();
    git(&tmp, &["add", "."]);
    git(&tmp, &["commit", "-m", "main"]);

    git(
        &tmp,
        &["merge", "--no-ff", "feature", "-m", "merge feature"],
    );
    let merge_oid = git(&tmp, &["rev-parse", "HEAD"]);

    // Without explicit parent selection, merge is still refused.
    let err = changes_for_commit_with_parent(&tmp, &merge_oid, None).expect_err("merge refused");
    assert!(matches!(err, ChangeRefusal::MergeCommit { parents: 2, .. }));

    // Against first parent (main), feat.txt was added.
    let p1 = changes_for_commit_with_parent(&tmp, &merge_oid, Some(MergeParent::FirstParent))
        .expect("first parent");
    assert_eq!(p1.files.len(), 1);
    assert_eq!(p1.files[0].path, "feat.txt");

    // Against second parent (feature), main.txt was added.
    let p2 =
        changes_for_commit_with_parent(&tmp, &merge_oid, Some(MergeParent::Parent { index: 2 }))
            .expect("second parent");
    assert_eq!(p2.files.len(), 1);
    assert_eq!(p2.files[0].path, "main.txt");

    // Out-of-range parent index is refused.
    let oob =
        changes_for_commit_with_parent(&tmp, &merge_oid, Some(MergeParent::Parent { index: 3 }))
            .expect_err("parent 3 out of range");
    assert!(matches!(oob, ChangeRefusal::Git { .. }));

    let _ = std::fs::remove_dir_all(&tmp);
}
