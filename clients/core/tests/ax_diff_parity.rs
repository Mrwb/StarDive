use freefall_client_core::ax_diff::{AxDiffTracker, AxTreeNode, PrunedAxNode, prune_ax_tree};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Deserialize)]
struct ParityFixture {
    frame: [i32; 2],
    max_nodes: usize,
    move_threshold_norm: i32,
    snapshot_1: AxTreeNode,
    snapshot_2: AxTreeNode,
    expected_pruned_1: Vec<PrunedAxNode>,
    expected_diff_1: Vec<String>,
    expected_diff_2: Vec<String>,
}

#[test]
fn rust_ax_diff_matches_golden_cross_platform_fixture() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture_path = manifest_dir.join("../../tests/fixtures/ax_diff_parity.json");
    let raw = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", fixture_path.display()));
    let fixture: ParityFixture = serde_json::from_str(&raw).expect("valid fixture json");

    let pruned_1 = prune_ax_tree(
        &fixture.snapshot_1,
        fixture.frame[0],
        fixture.frame[1],
        fixture.max_nodes,
    );
    assert_eq!(pruned_1, fixture.expected_pruned_1);

    let mut tracker = AxDiffTracker::new(fixture.move_threshold_norm);
    assert_eq!(tracker.update(&pruned_1), fixture.expected_diff_1);
    assert!(tracker.update(&pruned_1).is_empty());

    let pruned_2 = prune_ax_tree(
        &fixture.snapshot_2,
        fixture.frame[0],
        fixture.frame[1],
        fixture.max_nodes,
    );
    assert_eq!(tracker.update(&pruned_2), fixture.expected_diff_2);
}
