import ApplicationServices
import CoreGraphics
import CoreVideo
import Foundation
import os
import ScreenCaptureKit
import Testing
@testable import FreefallClient
@testable import FreefallCore

@Suite("Event-Driven Verification Lifecycle")
struct VerificationLifecycleTests {
    private static let display = DisplayGeometry(id: 1, x: 0, y: 0, widthPt: 1280, heightPt: 800, scale: 1)
    private static let layout = DisplayTopology([
        ScreenEndpoint(id: 7, parent: nil, active: true, rect: CGRect(x: 0, y: 0, width: 1280, height: 800), scale: 1, rotation: 0),
        ScreenEndpoint(id: 3, parent: nil, active: true, rect: CGRect(x: -1280, y: 0, width: 1280, height: 800), scale: 1, rotation: 0),
    ], main: 7)!
    private static let selection = LinkedDisplays(layout: layout, foreground: 7, references: [3])!

    private final class ManualClock {
        private let nanos = OSAllocatedUnfairLock(initialState: UInt64(0))
        let clock: SessionClock
        init() {
            let lock = nanos
            self.clock = SessionClock(startNanos: 0, uptimeNanos: { lock.withLock { $0 } })
        }
        func set(seconds: Double) {
            nanos.withLock { $0 = UInt64(max(0, seconds) * 1_000_000_000) }
        }
        func advance(seconds: Double) {
            nanos.withLock { $0 &+= UInt64(max(0, seconds) * 1_000_000_000) }
        }
    }

    private static func uniformGrid(_ luma: UInt8 = 240, width: Int = 1280, height: Int = 800) -> FrameLumaGrid {
        FrameLumaGrid(
            cols: FrameGate.cols,
            rows: FrameGate.rows,
            width: width,
            height: height,
            samples: [UInt8](repeating: luma, count: FrameGate.cols * FrameGate.rows)
        )
    }

    private static func gridWithCornerPatch(width: Int = 1280, height: Int = 800) -> FrameLumaGrid {
        var samples = [UInt8](repeating: 240, count: FrameGate.cols * FrameGate.rows)
        for r in 0..<8 {
            for c in 0..<8 {
                samples[r * FrameGate.cols + c] = 20
            }
        }
        return FrameLumaGrid(cols: FrameGate.cols, rows: FrameGate.rows, width: width, height: height, samples: samples)
    }

    private static func gridWithCenterPatch(width: Int = 1280, height: Int = 800) -> FrameLumaGrid {
        var samples = [UInt8](repeating: 240, count: FrameGate.cols * FrameGate.rows)
        for r in 72..<88 {
            for c in 120..<136 {
                samples[r * FrameGate.cols + c] = 20
            }
        }
        return FrameLumaGrid(cols: FrameGate.cols, rows: FrameGate.rows, width: width, height: height, samples: samples)
    }

    // MARK: - 1. Pre-execution evidence stays valid until the action finishes when the target has not changed

    @MainActor
    private func send(_ item: [String: JSONValue], to s: ClientSession) async throws -> ExecOutcome {
        var result: ExecOutcome?
        s.events.commandDone = { _, out in result = out }
        s.handle(Envelope(type: EventType.commands, ts: 0, data: ["cmds": [.object(item)]]))
        let deadline = ContinuousClock.now + .seconds(2)
        while result == nil && ContinuousClock.now < deadline { await Task.yield() }
        return try #require(result)
    }

    @MainActor
    @Test("Pre-action click-to-type evidence stays valid past 1.5s until execution completes")
    func afterClickEvidenceSurvivesModelLatencyBeforeTypeCompletes() async throws {
        let poster = RecordingPoster()
        var config = SessionConfig()
        config.mode = .background
        config.captureEnabled = false
        config.inputTap = false
        config.seedDirect = true
        config.confirmations = false
        config.staleMs = 1500
        let s = ClientSession(config: config, overlay: nil, poster: poster)
        defer { s.close() }
        s.readClickTarget = { _ in nil }
        s.readAppClickTarget = { _, _ in nil }
        s.readFocusedTarget = { nil }
        s.readAppFocusedTarget = { _ in nil }
        s.startLive(provider: LiveProviders.raixisStarDive)
        s.handle(Envelope(type: EventType.liveState, ts: 0,
                          data: ["on": true, "provider": .string(LiveProviders.raixisStarDive)]))
        s.executor.lastPID = 42
        let target = ProcessIdentity(pid: 42, startSec: 1, startUsec: 0)
        s.executor.processIdentity = { _ in target }
        s.executor.targetAlive = { $0 == target }
        s.executor.screenClickProcess = { _ in target }
        s.executor.preferAX = true
        var typedText: String?
        s.executor.pixelHit = { pid, _ in
            Executor.PixelHit(pid: pid, frame: CGRect(x: 600, y: 380, width: 120, height: 40),
                              enabled: true, insert: { _, text in
                typedText = text
                return ExecOutcome(ok: true, via: "ax-insert")
            }, press: nil)
        }
        let endpoint = ScreenEndpoint(id: Self.display.id, parent: nil, active: true,
                                      rect: CGRect(x: 0, y: 0, width: 1280, height: 800), scale: 1, rotation: 0)
        s.inventory = { DisplayTopology([endpoint], main: endpoint.id) }

        let now = s.clock.now()
        // Frame 1 captured 2.7s ago; click binds background field.
        s.recordFrame(CapturedFrame(
            jpeg: Data([0xFF, 0xD8]), seq: 1, ts: now - 2.7, width: 1280, height: 800,
            display: Self.display, changedRect: nil, captured: now - 2.7, lumaGrid: Self.uniformGrid()
        ))
        // Step 1 click binds a background field and records its command ID.
        let clickOut = try await send([
            "cmd_id": "click_1", "line": "click 640 400", "mode": "background", "frame_seq": 1,
        ], to: s)
        #expect(clickOut.ok)

        // Post-click frame 2 arrived 2.5s ago (> 1.5s staleMs); model took 2.5s before emitting `type`.
        // Latest heartbeat (seq 3) confirms screen is live and unchanged.
        s.recordFrame(CapturedFrame(
            jpeg: Data([0xFF, 0xD8]), seq: 2, ts: now - 2.5, width: 1280, height: 800,
            display: Self.display, changedRect: [], captured: now - 2.5, lumaGrid: Self.uniformGrid()
        ))
        s.recordFrame(CapturedFrame(
            jpeg: Data([0xFF, 0xD8]), seq: 3, ts: now, width: 1280, height: 800,
            display: Self.display, changedRect: [], captured: now, lumaGrid: Self.uniformGrid()
        ))

        let typeOut = try await send([
            "cmd_id": "type_2", "line": "type \"hello\"", "mode": "background",
            "frame_seq": 2, "after_click": "click_1",
        ], to: s)
        #expect(typeOut.ok, "Expected after_click type to succeed past 1.5s, got: \(typeOut.error ?? "nil")")
        #expect(typedText == "hello")
    }

    @MainActor
    @Test("Multi-display click evidence stays valid past 1.5s when only an unrelated corner changed, but still blocks target mutation")
    func linkedDisplayEvidenceSurvivesUnrelatedChangePastStaleMs() async throws {
        let poster = RecordingPoster()
        var config = SessionConfig()
        config.mode = .drive
        config.captureEnabled = false
        config.inputTap = false
        config.seedDirect = true
        config.confirmations = false
        config.linkedDisplays = Self.selection
        config.sharedDisplayID = 7
        config.staleMs = 1500
        let s = ClientSession(config: config, overlay: nil, poster: poster)
        defer { s.close() }
        s.readClickTarget = { _ in nil }
        s.readAppClickTarget = { _, _ in nil }
        s.startLive(provider: LiveProviders.raixisStarDive)
        s.handle(Envelope(type: EventType.liveState, ts: 0,
                          data: ["on": true, "provider": .string(LiveProviders.raixisStarDive)]))
        s.inventory = { Self.selection.layout }
        let linked = LinkedDisplayCapture(Self.selection, options: CaptureOptions(), clock: s.clock)
        s.linkedCapture = linked
        let target = ProcessIdentity(pid: 42, startSec: 1, startUsec: 0)
        s.executor.frontmostPID = { 42 }
        s.executor.processIdentity = { _ in target }
        s.executor.targetAlive = { $0 == target }
        s.executor.screenClickProcess = { _ in target }

        let geom = DisplayGeometry(id: 7, x: 0, y: 0, widthPt: 1280, heightPt: 800, scale: 1)
        let now = s.clock.now()
        // Seq 1 captured 2.2s ago (> 1.5s staleMs).
        s.recordFrame(CapturedFrame(
            jpeg: Data([0xFF, 0xD8]), seq: 1, ts: now - 2.2, width: 1280, height: 800,
            display: geom, changedRect: nil, captured: now - 2.2, lumaGrid: Self.uniformGrid()
        ))
        // Unrelated top-left corner changed 1.7s ago while click target (640, 400) is untouched.
        s.recordFrame(CapturedFrame(
            jpeg: Data([0xFF, 0xD8]), seq: 2, ts: now - 1.7, width: 1280, height: 800,
            display: geom, changedRect: [0, 0, 40, 40], captured: now - 1.7, lumaGrid: Self.gridWithCornerPatch()
        ))
        // Model replies now (> 1.5s after seq 1). Target patch is unchanged -> MUST succeed.
        let okClick = try await send([
            "cmd_id": "c_ok", "line": "click 640 400", "mode": "drive", "frame_seq": 1,
            "target": ["x": 640, "y": 400, "display": 7],
        ], to: s)
        #expect(okClick.ok, "Unchanged target on live screen must not fail stale_target at 2.2s: \(okClick.error ?? "")")

        // Now mutate the center ROI (640, 400) -> MUST still reject with stale_target!
        s.recordFrame(CapturedFrame(
            jpeg: Data([0xFF, 0xD8]), seq: 3, ts: s.clock.now(), width: 1280, height: 800,
            display: geom, changedRect: [600, 360, 80, 80], captured: s.clock.now(), lumaGrid: Self.gridWithCenterPatch()
        ))
        let blocked = try await send([
            "cmd_id": "c_mutated", "line": "click 640 400", "mode": "drive", "frame_seq": 1,
            "target": ["x": 640, "y": 400, "display": 7],
        ], to: s)
        #expect(!blocked.ok && blocked.error == "stale_target")
    }

    // MARK: - 2. Post-action verification phase captures UI changes immediately

    @Test("FramePacer sends UI change immediately after an unchanged quiet proof frame without 250ms throttle")
    func framePacerCapturesPostActionChangeImmediatelyAfterQuietFrame() {
        var pacer = FramePacer(minInterval: 0.25)
        // Initial frame at t=0.0
        #expect(pacer.onSample(changed: true, now: 0.0, lastSent: -1, heartbeat: 1.0, captured: 0.0, afterHold: false) == .sendNow)

        // Action finishes at t=1.00 -> enter verification phase.
        _ = pacer.noteBoundary(after: 1.00, allowUnchanged: true)

        // Quiet unchanged frame at t=1.05 proves liveness after action.
        #expect(pacer.onSample(changed: false, now: 1.05, lastSent: 0.0, heartbeat: 1.0, captured: 1.05, afterHold: false) == .sendNow)
        #expect(!pacer.hasActionBoundary)

        // Only 30ms later (t=1.08 < 1.05 + 0.25!), the UI actually changes -> MUST capture immediately!
        let decision = pacer.onSample(changed: true, now: 1.08, lastSent: 1.05, lastAttempt: 1.05,
                                      heartbeat: 1.0, captured: 1.08, afterHold: false)
        #expect(decision == .sendNow, "Post-action UI change must bypass 250ms cruise throttle even right after a quiet frame")

        // Second-stage UI transition 80ms later (t=1.16 < 1.08 + 0.25!) -> MUST also send immediately!
        let stage2 = pacer.onSample(changed: true, now: 1.16, lastSent: 1.08, lastAttempt: 1.08,
                                    heartbeat: 1.0, captured: 1.16, afterHold: false)
        #expect(stage2 == .sendNow, "Multi-stage post-action UI transition must capture promptly instead of waiting 250ms")
    }

    @Test("ScreenCapturer emits post-action UI repaint immediately even 50ms after actionQuietDelay snapshot")
    func screenCapturerEmitsImmediateScreenshotOnPostActionRepaint() throws {
        let base = try StarDiveSamplingTests.buffer(fill: StarDiveSamplingTests.grayBGRA(90))
        let repainted = try StarDiveSamplingTests.buffer(fill: StarDiveSamplingTests.grayBGRA(210))
        let box = StarDiveSamplingTests.TraceBox()
        var now = 0.0
        let c = StarDiveSamplingTests.makeCapturer(maxFPS: 4, heartbeat: 1.0, stardive: true, clockNow: { now }, box: box)
        defer { c.stop() }
        c.actionQuietDelay = 10
        c.snapshot = { _, done in done(base) }

        c.queue.sync {
            c.process(base, status: .complete, displayTime: nil, captured: 0.0)
        }
        try #require(box.frames.count == 1)

        // Action posted at t=1.00; quiet boundary snapshot fires at t=1.15.
        c.noteStarDiveBoundary(after: 1.00, allowUnchanged: true)
        c.queue.sync {
            now = 1.15
            c.flushActionBoundary()
        }
        c.queue.sync {}
        try #require(box.frames.count == 2)
        #expect(box.frames[1].changedRect == [])

        // Real UI change arrives 50ms later (t=1.20 < 1.15 + 0.25!). Must emit immediately without deferring!
        c.queue.sync {
            now = 1.20
            c.process(repainted, status: .complete, displayTime: nil, captured: 1.20)
            #expect(!c.hasPending, "Post-action UI change should send immediately rather than deferring")
        }
        #expect(box.frames.count == 3)
        #expect(box.frames.last?.captured == 1.20)
        #expect(box.frames.last?.changedRect?.isEmpty == false)
    }

    @MainActor
    @Test("ClientSession still arms post-action verification capture when a posted action returns effect_unknown")
    func finishArmsPostActionCaptureForPostedEffectUnknown() throws {
        var config = SessionConfig()
        config.captureEnabled = false
        config.inputTap = false
        let s = ClientSession(config: config)
        defer { s.close() }
        let box = StarDiveSamplingTests.TraceBox()
        var now = 1.0
        let c = StarDiveSamplingTests.makeCapturer(maxFPS: 4, heartbeat: 1.0, stardive: true, clockNow: { now }, box: box)
        c.actionQuietDelay = 10
        s.capturer = c
        s.startLive(provider: LiveProviders.raixisStarDive)
        s.handle(Envelope(type: EventType.liveState, ts: 0,
                          data: ["on": true, "provider": .string(LiveProviders.raixisStarDive)]))

        let base = try StarDiveSamplingTests.buffer(fill: StarDiveSamplingTests.grayBGRA(100))
        c.queue.sync { c.process(base, status: .complete, displayTime: nil, captured: 1.0) }

        now = 1.5
        let cmd = WireCommand(cmdID: "q1", line: "press cmd+q", frameSeq: 1, mode: "drive")
        s.inFlight = cmd
        s.finish(cmd, ExecOutcome(ok: false, error: "effect_unknown", via: "pid-events", postedAt: 1.5,
                                  observed: ["posted": "6", "quit": "unverified"]))
        #expect(c.queue.sync { c.pacer.hasActionBoundary })
    }

    // MARK: - 3. Frontend must not prematurely time out before app finishes quitting / settling

    @Test("Frontend quit receipt waits past 1s for slow app shutdown instead of returning premature effect_unknown")
    func quitReceiptHandlesSlowAppShutdownPastOneSecond() {
        let manual = ManualClock()
        let poster = RecordingPoster()
        let e = Executor(mode: .drive, poster: poster, clock: manual.clock)
        #expect(e.quitSettleTimeout >= 3.0, "Default quitSettleTimeout must not cut off normal 1.5-3s app shutdowns")

        let target = ProcessIdentity(pid: 42, startSec: 1, startUsec: 0)
        e.frontmostPID = { 42 }
        e.targetAlive = { $0 == target }
        e.quitWindow = ClientTests.quitWindow
        var checks = 0
        // App finishes exiting at 1.8s after Cmd+Q (previously failed effect_unknown at 1.0s!).
        e.hasExited = { _ in
            checks += 1
            if checks > 1 { manual.advance(seconds: 0.30) }
            return manual.clock.now() >= 1.8
        }

        let out = e.execute(CommandParser.parse("press cmd+q")!.command!, mapping: nil, frameRecipient: target)
        #expect(out.ok, "App exiting at 1.8s must succeed, not prematurely fail with \(out.error ?? "nil")")
        #expect(out.observed["quit"] == "exited")
    }

    @Test("Frontend AX type and frontmost settle timeouts accommodate slower async apps without delaying fast ones")
    func frontendSettleTimeoutsAllowAsyncApps() {
        let e = Executor(mode: .drive, poster: RecordingPoster())
        #expect(e.axTypeSettleTimeout >= 0.5)
        #expect(e.frontmostWait >= 1.0)
    }
}
