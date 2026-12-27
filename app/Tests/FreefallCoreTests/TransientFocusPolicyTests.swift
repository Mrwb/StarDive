import FreefallCore
import Testing

@Suite struct TransientFocusPolicyTests {
    @Test func securityAndAuthPromptsAreClassifiedDistinctlyFromHelpersAndApps() {
        #expect(TransientFocusPolicy.classify(bundleID: "com.apple.SecurityAgent") == .securityPrompt)
        #expect(TransientFocusPolicy.classify(bundleID: "com.apple.LocalAuthentication.UIAgent") == .securityPrompt)
        #expect(TransientFocusPolicy.classify(bundleID: "com.apple.universalaccessAuthWarn") == .securityPrompt)
        #expect(TransientFocusPolicy.classify(bundleID: "com.apple.TextInputMenuAgent") == .benignHelper)
        #expect(TransientFocusPolicy.classify(bundleID: "com.apple.ViewBridgeAuxiliary") == .benignHelper)
        #expect(TransientFocusPolicy.classify(bundleID: "com.apple.inputmethod.SCIM") == .benignHelper)
        #expect(TransientFocusPolicy.classify(bundleID: "com.apple.Safari") == .application)
        #expect(TransientFocusPolicy.classify(bundleID: nil) == .application)
        #expect(TransientFocusPolicy.classify(bundleID: "   ") == .application)
    }

    @Test func finalReviewGateEnforcesTakeoverCooldownOnlyForMutatingActions() {
        let gate = FinalReviewGate(takeoverCooldownSeconds: 0.45)
        gate.recordInterrupt(at: 10.0, advanceEpoch: false)

        // Within cooldown: mutating action even with fresh post-interrupt frame is vetoed.
        let duringCooldown = gate.evaluateAction(ActionReviewContext(
            frameTs: 10.10,
            capturedTs: 10.10,
            nowTs: 10.20,
            isMutating: true
        ))
        #expect(duringCooldown == .veto(gate: .gate1TemporalEpoch, error: "stale_context", detail: "takeover_cooldown"))
        #expect(gate.inTakeoverCooldown(at: 10.20) == true)

        // Read-only action during cooldown is still allowed when frame is fresh.
        let readOnlyDuringCooldown = gate.evaluateAction(ActionReviewContext(
            frameTs: 10.10,
            capturedTs: 10.10,
            nowTs: 10.20,
            isMutating: false
        ))
        #expect(readOnlyDuringCooldown == .allow(remainingWaitMs: nil))

        // After cooldown elapses: mutating action proceeds.
        let afterCooldown = gate.evaluateAction(ActionReviewContext(
            frameTs: 10.30,
            capturedTs: 10.30,
            nowTs: 10.50,
            isMutating: true
        ))
        #expect(afterCooldown == .allow(remainingWaitMs: nil))
        #expect(gate.inTakeoverCooldown(at: 10.50) == false)
    }

    @Test func eventPlannerAvoidsSplittingDoubleSpaceAcrossUnicodeChunkBoundary() throws {
        var held = HeldState()
        // 19 chars + two spaces + "end": boundary falls right between the two spaces.
        let text = "1234567890123456789  end"
        let events = try EventPlanner.plan(.type(text: text), mapping: nil, held: &held)
        let chunks = events.compactMap(\.text)
        #expect(chunks.joined() == text)
        #expect(chunks.count == 2)
        #expect(chunks[0] == "1234567890123456789")
        #expect(chunks[1] == "  end")
    }
}
