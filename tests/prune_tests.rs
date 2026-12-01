mod common;
use common::TestContext;
use std::fs::{self, File};
use std::io::Write;
use std::process::Command;
use std::thread;
use std::time::Duration;

#[test]
fn test_count_based_pruning() {
    let tmp = std::env::temp_dir().join(format!(
        "vcopy_test_prune_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    let _ = fs::remove_dir_all(&tmp);

    let src = tmp.join("src");
    let dst = tmp.join("dst");
    fs::create_dir_all(&src).unwrap();
    let doc = src.join("data.bin");

    for i in 1..=4 {
        let mut f = File::create(&doc).unwrap();
        writeln!(f, "run {}", i).unwrap();
        thread::sleep(Duration::from_millis(1050));

        let status = Command::new(env!("CARGO_BIN_EXE_vcopy"))
            .arg("-n")
            .arg("2")
            .arg(&src)
            .arg(&dst)
            .status()
            .unwrap();
        assert!(status.success());
    }

    let hist = dst.join(".version-history");
    let count = fs::read_dir(&hist)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .count();
    assert_eq!(count, 2);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_prune_preserves_older_snapshot_restore() {
    let ctx = TestContext::new("prune_integrity");

    // Run 1 (Baseline v1): file1="v1", file2="f2_v1"
    ctx.write_src_file("file1.txt", b"v1 content");
    ctx.write_src_file("file2.txt", b"f2_v1 content");
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("create")
        .arg(&ctx.src)
        .arg(&ctx.dst)
        .status()
        .unwrap();
    assert!(st.success());

    // Run 2 (Archives S1=v1, live becomes v2): file1 modified to "v2", file2 untouched ("f2_v1")
    ctx.write_src_file("file1.txt", b"v2 content");
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("create")
        .arg(&ctx.src)
        .arg(&ctx.dst)
        .status()
        .unwrap();
    assert!(st.success());

    // Run 3 (Archives S2=v2, live becomes v3): file1="v3", file2 modified to "f2_v2" (displacing "f2_v1" into S2!)
    ctx.write_src_file("file1.txt", b"v3 content");
    ctx.write_src_file("file2.txt", b"f2_v2 content");
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("create")
        .arg(&ctx.src)
        .arg(&ctx.dst)
        .status()
        .unwrap();
    assert!(st.success());

    // Run 4 (Archives S3=v3, live becomes v4): file1="v4"
    ctx.write_src_file("file1.txt", b"v4 content");
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("create")
        .arg(&ctx.src)
        .arg(&ctx.dst)
        .status()
        .unwrap();
    assert!(st.success());

    let hist_dir = ctx.dst.join(".version-history");
    let mut snaps: Vec<_> = fs::read_dir(&hist_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.len() == 17 && n.contains('_'))
        .collect();
    snaps.sort();
    assert_eq!(snaps.len(), 3);

    // Rename S1 to an earlier hour (e.g. 2020-01-01_010000) so GFS pruning keeps S1 and S3,
    // and prunes the INTERMEDIATE snapshot S2 (where "f2_v1 content" was displaced!).
    let old_s1_name = "2020-01-01_010000";
    fs::rename(hist_dir.join(&snaps[0]), hist_dir.join(old_s1_name)).unwrap();

    // Run GFS prune with keep-hourly=2 (keeps S3 in current hour and old_s1_name in 2020 hour; prunes intermediate S2!)
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("prune")
        .arg("--keep-hourly")
        .arg("2")
        .arg("--keep-daily")
        .arg("2")
        .arg("--keep-weekly")
        .arg("2")
        .arg("--keep-monthly")
        .arg("2")
        .arg("--keep-yearly")
        .arg("2")
        .arg(&ctx.dst)
        .status()
        .unwrap();
    assert!(st.success());

    // S2 must have been pruned, leaving old_s1_name and S3
    assert!(hist_dir.join(old_s1_name).is_dir());
    assert!(!hist_dir.join(&snaps[1]).exists());
    assert!(hist_dir.join(&snaps[2]).is_dir());

    // Restore from S1 (old_s1_name): must have both file1="v1 content" AND file2="f2_v1 content"
    // (which had to be preserved from S2 into S1 when S2 was pruned!)
    let restore_s1 = ctx.dir.join("restored_s1");
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("restore")
        .arg("--target-time")
        .arg(old_s1_name)
        .arg(&ctx.dst)
        .arg(&restore_s1)
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(
        fs::read_to_string(restore_s1.join("file1.txt")).unwrap(),
        "v1 content"
    );
    assert_eq!(
        fs::read_to_string(restore_s1.join("file2.txt")).unwrap(),
        "f2_v1 content"
    );

    // Restore from S3 (snaps[2]): must have file1="v3 content" and file2="f2_v2 content"
    let restore_s3 = ctx.dir.join("restored_s3");
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("restore")
        .arg("--target-time")
        .arg(&snaps[2])
        .arg(&ctx.dst)
        .arg(&restore_s3)
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(
        fs::read_to_string(restore_s3.join("file1.txt")).unwrap(),
        "v3 content"
    );
    assert_eq!(
        fs::read_to_string(restore_s3.join("file2.txt")).unwrap(),
        "f2_v2 content"
    );

    // Restore latest: must have file1="v4 content" and file2="f2_v2 content"
    let restore_latest = ctx.dir.join("restored_latest");
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("restore")
        .arg(&ctx.dst)
        .arg(&restore_latest)
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(
        fs::read_to_string(restore_latest.join("file1.txt")).unwrap(),
        "v4 content"
    );
    assert_eq!(
        fs::read_to_string(restore_latest.join("file2.txt")).unwrap(),
        "f2_v2 content"
    );
}

#[test]
fn test_prune_ignores_non_snapshot_dirs_and_symlinks() {
    let ctx = TestContext::new("prune_safety");
    ctx.write_src_file("a.txt", b"v1");
    assert!(Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg(&ctx.src)
        .arg(&ctx.dst)
        .status()
        .unwrap()
        .success());

    ctx.write_src_file("a.txt", b"v2");
    assert!(Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg(&ctx.src)
        .arg(&ctx.dst)
        .status()
        .unwrap()
        .success());

    // Place a non-snapshot directory and a symlink to an external directory inside .version-history
    let hist_dir = ctx.dst.join(".version-history");
    let custom_dir = hist_dir.join("custom_notes_dir!");
    fs::create_dir_all(&custom_dir).unwrap();
    fs::write(custom_dir.join("keep.txt"), b"important").unwrap();

    let external_dir = ctx.dir.join("external_important");
    fs::create_dir_all(&external_dir).unwrap();
    fs::write(external_dir.join("do_not_delete.txt"), b"critical data").unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(&external_dir, hist_dir.join("2020-01-01_000000")).unwrap();

    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("prune")
        .arg("-n")
        .arg("0")
        .arg(&ctx.dst)
        .status()
        .unwrap();
    assert!(st.success());

    // Neither custom_dir nor external_dir may be deleted
    assert!(custom_dir.join("keep.txt").is_file());
    assert!(external_dir.join("do_not_delete.txt").is_file());
}

#[test]
fn test_flat_pruning_and_consolidation() {
    let ctx = TestContext::new("flat_prune");
    ctx.write_src_file("doc.txt", b"v1 content");

    // Run 1 (creates baseline with doc v1)
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("--flatten")
        .arg("create")
        .arg(&ctx.src)
        .arg(&ctx.dst)
        .status()
        .unwrap();
    assert!(st.success());

    std::thread::sleep(std::time::Duration::from_millis(1050));

    // Run 2 (Archives S1=v1, live becomes v2)
    ctx.write_src_file("doc.txt", b"v2 content");
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("create")
        .arg(&ctx.src)
        .arg(&ctx.dst)
        .status()
        .unwrap();
    assert!(st.success());

    std::thread::sleep(std::time::Duration::from_millis(1050));

    // Run 3 (Archives S2=v2, live becomes v3)
    ctx.write_src_file("doc.txt", b"v3 content");
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("create")
        .arg(&ctx.src)
        .arg(&ctx.dst)
        .status()
        .unwrap();
    assert!(st.success());

    let flat_manifest_path = ctx.dst.join(".version-history.baseline.json");
    let flat_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&flat_manifest_path).unwrap()).unwrap();
    assert_eq!(flat_json["snapshots"].as_array().unwrap().len(), 2);

    // Prune keeping only the latest 1 snapshot (-n 1)
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("prune")
        .arg("-n")
        .arg("1")
        .arg(&ctx.dst)
        .status()
        .unwrap();
    assert!(st.success());

    let flat_json_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&flat_manifest_path).unwrap()).unwrap();
    assert_eq!(flat_json_after["snapshots"].as_array().unwrap().len(), 1);

    // doc.v1.txt was in S1 (pruned) and was removed; doc.v2.txt is in S2 (kept) and must remain
    assert!(
        !ctx.dst.join("doc.v1.txt").exists(),
        "Obsolete version doc.v1.txt should have been pruned from disk"
    );
    assert!(
        ctx.dst.join("doc.v2.txt").is_file(),
        "Active version doc.v2.txt should remain on disk"
    );

    // Surviving snapshot must restore successfully
    let restore_out = ctx.dir.join("restored_surviving");
    let surviving_snap_name = flat_json_after["snapshots"][0]["snapshot_name"]
        .as_str()
        .unwrap();
    let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("restore")
        .arg("--target-time")
        .arg(surviving_snap_name)
        .arg(&ctx.dst)
        .arg(&restore_out)
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(
        fs::read(restore_out.join("doc.txt")).unwrap(),
        b"v2 content"
    );
}

#[test]
fn test_gfs_multi_tier_buckets_and_dry_run() {
    let ctx = TestContext::new("gfs_tiers");
    ctx.write_src_file("data.txt", b"base");

    assert!(Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("create")
        .arg(&ctx.src)
        .arg(&ctx.dst)
        .status()
        .unwrap()
        .success());

    let hist_dir = ctx.dst.join(".version-history");
    let template_manifest = fs::read_to_string(hist_dir.join("baseline.json")).unwrap();

    // Create synthetic snapshots spanning multiple hours, days, weeks, months, and years:
    // - Same hour (should keep latest 2025-06-20_104500, prune 2025-06-20_101500)
    // - Earlier hour on same day (2025-06-20_080000 -> kept by daily or hourly if >1)
    // - Earlier day in same week (2025-06-18_120000)
    // - Earlier week in same month (2025-06-02_120000)
    // - Earlier month in same year (2025-02-10_120000)
    // - Earlier year (2024-05-01_120000)
    let synthetic_snaps = [
        "2024-05-01_120000",
        "2025-02-10_120000",
        "2025-06-02_120000",
        "2025-06-18_120000",
        "2025-06-20_080000",
        "2025-06-20_101500",
        "2025-06-20_104500",
    ];

    for snap in &synthetic_snaps {
        let sdir = hist_dir.join(snap);
        fs::create_dir_all(&sdir).unwrap();
        fs::write(sdir.join("manifest.json"), &template_manifest).unwrap();
        fs::write(sdir.join("data.txt"), snap.as_bytes()).unwrap();
    }

    // 1. Test --dry-run with -n 1: must NOT delete any snapshot directories
    assert!(Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("prune")
        .arg("--dry-run")
        .arg("-v")
        .arg("-n")
        .arg("1")
        .arg(&ctx.dst)
        .status()
        .unwrap()
        .success());
    for snap in &synthetic_snaps {
        assert!(
            hist_dir.join(snap).is_dir(),
            "dry-run must not delete {}",
            snap
        );
    }

    // 2. Run GFS prune with 1 bucket per tier:
    // - hourly=1 keeps 2025-06-20_104500 (prunes 2025-06-20_101500 & 2025-06-20_080000 since daily bucket 2025-06-20 is already represented by 104500)
    // - daily=2 keeps 2025-06-20_104500 and 2025-06-18_120000
    // - weekly=2 keeps week of 2025-06-20 and week of 2025-06-02_120000
    // - monthly=2 keeps 2025-06 and 2025-02-10_120000
    // - yearly=2 keeps 2025 and 2024-05-01_120000
    assert!(Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("prune")
        .arg("-v")
        .arg("--keep-hourly")
        .arg("1")
        .arg("--keep-daily")
        .arg("2")
        .arg("--keep-weekly")
        .arg("2")
        .arg("--keep-monthly")
        .arg("2")
        .arg("--keep-yearly")
        .arg("2")
        .arg(&ctx.dst)
        .status()
        .unwrap()
        .success());

    // Redundant same-day/same-hour snapshots should be pruned
    assert!(!hist_dir.join("2025-06-20_101500").exists());
    assert!(!hist_dir.join("2025-06-20_080000").exists());

    // Representatives of each GFS tier must survive
    assert!(hist_dir.join("2025-06-20_104500").is_dir());
    assert!(hist_dir.join("2025-06-18_120000").is_dir());
    assert!(hist_dir.join("2025-06-02_120000").is_dir());
    assert!(hist_dir.join("2025-02-10_120000").is_dir());
    assert!(hist_dir.join("2024-05-01_120000").is_dir());
}

#[test]
fn test_no_defaults_flag_and_aliases() {
    let ctx = TestContext::new("no_defaults_flag");
    let hist_dir = ctx.dst.join(".version-history");
    fs::create_dir_all(&hist_dir).unwrap();

    // Create synthetic snapshots across multiple days, weeks, months, years:
    // Without -0, --keep-hourly 1 would still keep 7 daily, 4 weekly, 12 monthly, 1 yearly.
    // With -0, unspecified tiers default to 0, so only the newest snapshot + 1 hourly bucket survive.
    let synthetic_snaps = [
        "2025-06-20_104500",
        "2025-06-20_093000",
        "2025-06-18_120000", // older day
        "2025-06-02_120000", // older week
        "2025-02-10_120000", // older month
        "2024-05-01_120000", // older year
    ];
    for snap in &synthetic_snaps {
        let sdir = hist_dir.join(snap);
        fs::create_dir_all(&sdir).unwrap();
        let m = format!(
            "{{\"timestamp\":\"{}\",\"files\":{{}},\"deleted\":[]}}",
            snap
        );
        fs::write(sdir.join("manifest.json"), m).unwrap();
    }

    // Prune using `-0 --keep-hourly 1` (hourly=1 keeps 2025-06-20_104500; all other buckets=0)
    assert!(Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("prune")
        .arg("-0")
        .arg("--keep-hourly")
        .arg("1")
        .arg(&ctx.dst)
        .status()
        .unwrap()
        .success());

    assert!(hist_dir.join("2025-06-20_104500").is_dir());
    for pruned in &synthetic_snaps[1..] {
        assert!(
            !hist_dir.join(pruned).exists(),
            "Expected {} to be pruned when -0 zeroes unspecified defaults",
            pruned
        );
    }

    // Prune using `-0` alone (all buckets = 0): must prune all remaining historical snapshots (0 kept)
    assert!(Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("prune")
        .arg("-0")
        .arg(&ctx.dst)
        .status()
        .unwrap()
        .success());
    assert!(
        !hist_dir.join("2025-06-20_104500").exists(),
        "Expected 0 historical snapshots kept when all GFS buckets are 0"
    );

    // Verify aliases --zero-defaults and --no-keep-defaults also work with numeric args & path named '0'
    let src_zero = ctx.src.join("0");
    fs::create_dir_all(&src_zero).unwrap();
    fs::write(src_zero.join("file.txt"), "hello").unwrap();
    for flag in [
        "-0",
        "--no-defaults",
        "--zero-defaults",
        "--no-keep-defaults",
    ] {
        assert!(
            Command::new(env!("CARGO_BIN_EXE_vcopy"))
                .arg(flag)
                .arg("--daily")
                .arg("0")
                .arg(&src_zero)
                .arg(&ctx.dst)
                .status()
                .unwrap()
                .success(),
            "Failed with flag {}",
            flag
        );
    }
    assert!(ctx.dst.join("file.txt").is_file());
}

#[test]
fn test_keep_last_supplements_gfs_and_aliases() {
    let ctx = TestContext::new("keep_last_gfs");
    let hist_dir = ctx.dst.join(".version-history");
    fs::create_dir_all(&hist_dir).unwrap();

    // 5 snapshots in the same hour/day, plus 2 older snapshots from previous days/months.
    // With -0 --daily 2 --keep-last 3:
    // - --keep-last 3 preserves all 3 newest same-hour snapshots (105000, 104000, 103000)
    // - --daily 2 preserves 2025-06-20 (already kept) AND 2025-06-18_120000
    // - 2025-06-20_102000, 2025-06-20_101000, and 2025-02-10_120000 are pruned.
    let synthetic_snaps = [
        "2025-06-20_105000",
        "2025-06-20_104000",
        "2025-06-20_103000",
        "2025-06-20_102000",
        "2025-06-20_101000",
        "2025-06-18_120000",
        "2025-02-10_120000",
    ];
    for snap in &synthetic_snaps {
        let sdir = hist_dir.join(snap);
        fs::create_dir_all(&sdir).unwrap();
        let m = format!(
            "{{\"timestamp\":\"{}\",\"files\":{{}},\"deleted\":[]}}",
            snap
        );
        fs::write(sdir.join("manifest.json"), m).unwrap();
    }

    assert!(Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("prune")
        .arg("-0")
        .arg("--daily")
        .arg("2")
        .arg("--keep-last")
        .arg("3")
        .arg(&ctx.dst)
        .status()
        .unwrap()
        .success());

    // Newest 3 + older daily bucket must survive
    assert!(hist_dir.join("2025-06-20_105000").is_dir());
    assert!(hist_dir.join("2025-06-20_104000").is_dir());
    assert!(hist_dir.join("2025-06-20_103000").is_dir());
    assert!(hist_dir.join("2025-06-18_120000").is_dir());

    // Excess same-hour and out-of-budget older snapshots must be pruned
    assert!(!hist_dir.join("2025-06-20_102000").exists());
    assert!(!hist_dir.join("2025-06-20_101000").exists());
    assert!(!hist_dir.join("2025-02-10_120000").exists());

    // Now test -0 -l 2 (no GFS buckets, only keep-last 2)
    assert!(Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("prune")
        .arg("-0")
        .arg("-l")
        .arg("2")
        .arg(&ctx.dst)
        .status()
        .unwrap()
        .success());
    assert!(hist_dir.join("2025-06-20_105000").is_dir());
    assert!(hist_dir.join("2025-06-20_104000").is_dir());
    assert!(!hist_dir.join("2025-06-20_103000").exists());
    assert!(!hist_dir.join("2025-06-18_120000").exists());

    // Verify --last alias works too
    assert!(Command::new(env!("CARGO_BIN_EXE_vcopy"))
        .arg("prune")
        .arg("-0")
        .arg("--last")
        .arg("1")
        .arg(&ctx.dst)
        .status()
        .unwrap()
        .success());
    assert!(hist_dir.join("2025-06-20_105000").is_dir());
    assert!(!hist_dir.join("2025-06-20_104000").exists());
}

/// Older releases wrote an empty "<x>.deleted" marker even when a real file had that name.
/// Such a marker must neither occupy nor block the real file during consolidation.
#[test]
fn test_prune_empty_marker_never_replaces_recorded_file() {
    for marker_in_kept in [true, false] {
        let ctx = common::TestContext::new("prune_marker");
        let vcopy = |args: &[&str]| {
            let st = Command::new(env!("CARGO_BIN_EXE_vcopy"))
                .args(args)
                .status()
                .unwrap();
            assert!(st.success());
        };
        let src = ctx.src.to_str().unwrap();
        let dst = ctx.dst.to_str().unwrap();
        let hist = ctx.dst.join(".version-history");
        let snapshot_names = || {
            let mut names: Vec<String> = fs::read_dir(&hist)
                .unwrap()
                .flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let run = |o: &str| {
            ctx.write_src_file("o", o.as_bytes());
            vcopy(&["create", src, dst]);
            thread::sleep(Duration::from_millis(1050));
        };

        ctx.write_src_file("x.deleted", b"precious original");
        run("1");
        run("22");
        let kept = "2020-01-01_010000";
        fs::rename(hist.join(&snapshot_names()[0]), hist.join(kept)).unwrap();
        run("333"); // pruned, does not touch x.deleted
        ctx.write_src_file("x.deleted", b"replacement content, longer");
        run("4444"); // pruned, archives the original
        run("55555");

        let names = snapshot_names();
        let planted = if marker_in_kept { kept } else { &names[1] };
        fs::write(hist.join(planted).join("x.deleted"), b"").unwrap();

        vcopy(&["prune", "-0", "--yearly", "2", dst]);
        assert_eq!(
            fs::read(hist.join(kept).join("x.deleted")).unwrap(),
            b"precious original"
        );
    }
}
