import Foundation
import FreefallCore
import Testing

@Suite struct AXDiffTests {
    private struct ParityFixture: Codable {
        let frame: [Int]
        let max_nodes: Int
        let move_threshold_norm: Int
        let snapshot_1: AXTreeNode
        let snapshot_2: AXTreeNode
        let expected_pruned_1: [PrunedAXNode]
        let expected_diff_1: [String]
        let expected_diff_2: [String]
    }

    @Test func swiftAXDiffMatchesGoldenCrossPlatformFixture() throws {
        let testFile = URL(fileURLWithPath: #filePath)
        let repoRoot = testFile.deletingLastPathComponent().deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
        let fixtureURL = repoRoot.appendingPathComponent("tests/fixtures/ax_diff_parity.json")
        let data = try Data(contentsOf: fixtureURL)
        let fixture = try JSONDecoder().decode(ParityFixture.self, from: data)

        let pruned1 = AXDiff.prune(
            fixture.snapshot_1,
            frameWidth: fixture.frame[0],
            frameHeight: fixture.frame[1],
            maxNodes: fixture.max_nodes
        )
        #expect(pruned1 == fixture.expected_pruned_1)

        var tracker = AXDiffTracker(moveThresholdNorm: fixture.move_threshold_norm)
        #expect(tracker.update(pruned1) == fixture.expected_diff_1)
        #expect(tracker.update(pruned1).isEmpty)

        let pruned2 = AXDiff.prune(
            fixture.snapshot_2,
            frameWidth: fixture.frame[0],
            frameHeight: fixture.frame[1],
            maxNodes: fixture.max_nodes
        )
        #expect(tracker.update(pruned2) == fixture.expected_diff_2)
    }
}
