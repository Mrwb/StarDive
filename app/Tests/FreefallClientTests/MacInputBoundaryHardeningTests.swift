import Foundation
@testable import FreefallClient
import FreefallCore
import Testing

private final class FakePeriodStore: PeriodSubstitutionStore, @unchecked Sendable {
    var globalValue: Bool?
    var recovery: PeriodSubstitutionRecoveryState?
    var writeHistory: [Bool?] = []

    init(globalValue: Bool? = nil, recovery: PeriodSubstitutionRecoveryState? = nil) {
        self.globalValue = globalValue
        self.recovery = recovery
    }

    func readGlobalPeriodSubstitution() -> Bool? { globalValue }

    func writeGlobalPeriodSubstitution(_ value: Bool?) {
        globalValue = value
        writeHistory.append(value)
    }

    func readRecoveryState() -> PeriodSubstitutionRecoveryState? { recovery }

    func writeRecoveryState(_ state: PeriodSubstitutionRecoveryState?) { recovery = state }
}

@Suite struct MacInputBoundaryHardeningTests {
    @Test func executorRefusesKeyboardEventsWhenSecureInputIsActiveButStillReleasesHeldKeys() {
        let poster = RecordingPoster()
        let exec = Executor(mode: .drive, poster: poster)
        var secure = false
        exec.isSecureInputEnabled = { secure }

        let holdOut = exec.execute(.hold(key: "shift"), mapping: nil)
        #expect(holdOut.ok)
        #expect(exec.held.keys == ["shift"])

        // Turn on macOS Secure Event Input: typing and key press fail closed and release held keys.
        secure = true
        let typeOut = exec.execute(.type(text: "hello"), mapping: nil)
        #expect(!typeOut.ok)
        #expect(typeOut.error == "stale_target")
        #expect(typeOut.observed["reason"] == "secure_input_active")
        #expect(exec.held.isEmpty)
        #expect(poster.log.contains { $0.0.kind == .keyUp && $0.0.key == "shift" })
        #expect(!poster.log.contains { $0.0.kind == .unicode })

        let keyOut = exec.execute(.press(keys: ["a"]), mapping: nil)
        #expect(!keyOut.ok)
        #expect(keyOut.error == "stale_target")
        #expect(keyOut.observed["reason"] == "secure_input_active")
    }

    @Test func periodSubstitutionGuardSuppressesOnlyConsecutiveSpacesAndRecoversFromCrash() {
        let store = FakePeriodStore(globalValue: nil)
        let guardObj = PeriodSubstitutionGuard(store: store)

        // Single-space text never touches global preferences.
        guardObj.withGuard(for: "hello world") {
            #expect(store.writeHistory.isEmpty)
        }

        // Consecutive spaces disable substitution and restore unset (nil) on exit.
        guardObj.withGuard(for: "func  main()") {
            #expect(store.globalValue == false)
            #expect(store.recovery == PeriodSubstitutionRecoveryState(hadExplicitValue: false, originalValue: true))
            // Nested guard keeps depth count and does not restore early.
            guardObj.begin()
            guardObj.end()
            #expect(store.globalValue == false)
        }
        #expect(store.globalValue == nil)
        #expect(store.recovery == nil)
        #expect(store.writeHistory == [false, nil])

        // Crash recovery: leftover recovery marker restores explicit true on next startup.
        let crashedStore = FakePeriodStore(
            globalValue: false,
            recovery: PeriodSubstitutionRecoveryState(hadExplicitValue: true, originalValue: true)
        )
        let recovered = PeriodSubstitutionGuard(store: crashedStore).recoverIfNeeded()
        #expect(recovered)
        #expect(crashedStore.globalValue == true)
        #expect(crashedStore.recovery == nil)
    }

    @Test func executorAppliesPeriodSubstitutionGuardForConsecutiveSpaceTyping() {
        let store = FakePeriodStore(globalValue: true)
        let poster = RecordingPoster()
        let exec = Executor(mode: .drive, poster: poster)
        exec.periodSubstitutionGuard = PeriodSubstitutionGuard(store: store)

        let out = exec.execute(.type(text: "    indented"), mapping: nil)
        #expect(out.ok)
        #expect(store.writeHistory == [false, true])
        #expect(store.globalValue == true)
        #expect(store.recovery == nil)
    }

    @Test func waitFrontmostAbortsImmediatelyOnSecurityPromptAndToleratesTransientHelper() {
        let poster = RecordingPoster()
        let exec = Executor(mode: .drive, poster: poster)
        exec.frontmostWait = 0.4
        exec.frontmostPID = { 999 }
        exec.frontmostBundleID = { "com.apple.SecurityAgent" }

        let start = Date()
        let securityOK = exec.waitFrontmost(42)
        let elapsed = Date().timeIntervalSince(start)
        #expect(!securityOK)
        #expect(elapsed < 0.15)

        // Benign transient helper briefly in front, then target app regains focus.
        var polls = 0
        exec.frontmostWait = 0.05
        exec.frontmostPID = {
            polls += 1
            return polls >= 4 ? 42 : 777
        }
        exec.frontmostBundleID = {
            polls < 4 ? "com.apple.ViewBridgeAuxiliary" : "com.apple.Safari"
        }
        #expect(exec.waitFrontmost(42))
    }
}
