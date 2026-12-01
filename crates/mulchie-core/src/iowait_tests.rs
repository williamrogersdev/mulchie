use super::*;

const PS: &str = "\
  362   0.4 /System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/Metadata.framework/Versions/A/Support/mds
  494 208.4 /System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/Metadata.framework/Versions/A/Support/mds_stores
  337   2,5 /System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/FSEvents.framework/Versions/A/Support/fseventsd
70703   3.0 /System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/Metadata.framework/Versions/A/Support/mdworker_shared
70704   4.0 /System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/Metadata.framework/Versions/A/Support/mdworker_shared
  646  16.1 /System/Library/Frameworks/CoreSpotlight.framework/corespotlightd
80988 113.8 /Users/u/.bun/bin/bun
91315   3.0 /Applications/Claude.app/Contents/MacOS/Claude Helper (Renderer)
garbage line
";

fn home() -> PathBuf {
    PathBuf::from("/Users/u")
}

fn groups() -> Vec<IoGroup> {
    let fsmon: Vec<(u32, f32)> = (0..43).map(|i| (5_000 + i, 0.1)).collect();
    io_groups(&parse_ps(PS), &fsmon)
}

fn input<'a>(groups: &'a [IoGroup], indexed: &'a [PathBuf], home: &'a Path) -> IoInput<'a> {
    IoInput {
        now: 1_000,
        load1: 87.0,
        cores: 16,
        cpu_pct: 74.0,
        groups,
        indexed,
        home,
        fsmonitor_plan: None,
    }
}

#[test]
fn ps_lines_parse_with_spaces_and_comma_decimals() {
    let v = parse_ps(PS);
    assert_eq!(v.len(), 8, "{v:#?}");
    assert_eq!(v[1].name, "mds_stores");
    assert!((v[1].cpu_pct - 208.4).abs() < 0.01);
    assert!((v[2].cpu_pct - 2.5).abs() < 0.01, "a comma decimal");
    assert_eq!(v[7].name, "Claude Helper (Renderer)");
}

#[test]
fn only_io_heavy_processes_are_grouped_busiest_first() {
    let g = groups();
    let names: Vec<&str> = g.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(names[0], "mds_stores");
    assert!(
        !names.contains(&"bun"),
        "busy, but not an I/O process we know"
    );
    let w = g.iter().find(|g| g.name == "mdworker_shared").unwrap();
    assert_eq!(w.count, 2);
    let f = g.iter().find(|g| g.name == FSMONITOR).unwrap();
    assert_eq!(f.count, 43);
    // mds, mds_stores, mdworker_shared ×2, corespotlightd.
    assert!((spotlight_cpu(&g) - 231.9).abs() < 0.1);
}

#[test]
fn disk_bound_needs_a_load_well_above_the_cores_and_cpu_with_room() {
    assert!(disk_bound(87.0, 16, 74.0), "the 2026-12-01 machine");
    assert!(disk_bound(24.0, 16, 30.0));
    assert!(!disk_bound(20.0, 16, 30.0), "load not well above the cores");
    assert!(!disk_bound(87.0, 16, 95.0), "CPU bound: every core busy");
    assert!(!disk_bound(87.0, 0, 10.0));
}

#[test]
fn a_disk_bound_load_names_the_io_heavy_processes_and_points_at_spotlight() {
    let g = groups();
    let h = home();
    let indexed = vec![h.join("Library/Developer"), h.join(".claude")];
    let f = assess(&input(&g, &indexed, &h));
    assert_eq!(f.len(), 2, "{f:#?}");
    let load = &f[0];
    assert_eq!(load.kind, FindingKind::DiskBoundLoad);
    assert_eq!(load.severity, Severity::High, "87 on 16 is past 3 per core");
    assert!(
        load.title.contains("waiting on disk, not CPU"),
        "{}",
        load.title
    );
    assert!(load.why.contains("mds_stores 2.1 cores"), "{}", load.why);
    assert!(
        load.why.contains("git fsmonitor--daemon ×43"),
        "{}",
        load.why
    );
    assert!(!load.why.contains("bun"));
    assert_eq!(load.evidence.culprits[0].key, "process:mds_stores");
    let routes: Vec<String> = load
        .suggested
        .iter()
        .filter_map(|s| s.api_request.as_ref().map(|r| r.route.clone()))
        .collect();
    assert_eq!(routes[0], "/v1/findings?kind=spotlight_indexing");
    let spot = &f[1];
    assert_eq!(spot.kind, FindingKind::SpotlightIndexing);
    assert_eq!(spot.severity, Severity::High, "over two cores");
    assert!(
        spot.title
            .starts_with("Spotlight is indexing 2 developer folders"),
        "{}",
        spot.title
    );
    assert!(
        spot.why.contains("~/Library/Developer, ~/.claude"),
        "{}",
        spot.why
    );
    assert!(
        spot.why.contains("System Settings › Spotlight"),
        "{}",
        spot.why
    );
    assert!(spot.why.contains("does not change this setting"));
}

#[test]
fn nothing_when_the_cpu_is_the_bottleneck_or_spotlight_is_quiet() {
    let g = groups();
    let h = home();
    let mut i = input(&g, &[], &h);
    i.cpu_pct = 97.0;
    assert!(assess(&i).is_empty(), "CPU bound and nothing indexed");
    let quiet = io_groups(&parse_ps("1 0.5 /x/mds_stores\n"), &[]);
    let indexed = vec![h.join(".claude")];
    let mut i = input(&quiet, &indexed, &h);
    i.load1 = 10.0;
    assert!(assess(&i).is_empty(), "indexed, but the indexer is idle");
}

#[test]
fn spotlight_candidates_are_the_roots_and_developer_folders_without_overlap() {
    let h = home();
    let roots = vec![
        h.join("Developer"),
        h.join("Developer/repackify"),
        h.clone(),
    ];
    let c = spotlight_candidates(&h, &roots);
    assert_eq!(
        c,
        vec![
            h.join("Developer"),
            h.join(".claude"),
            h.join("Library/Developer"),
            h.join("Library/Caches"),
        ]
    );
}
