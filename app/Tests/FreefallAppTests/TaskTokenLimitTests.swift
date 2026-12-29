import Foundation
import Testing
@testable import FreefallApp
import FreefallCore

@MainActor
struct TaskTokenLimitTests {
    @Test(arguments: [AppEdition.official, .openSource])
    func onlyAnExplicitIntegerZeroDisablesTheTaskLimit(edition: AppEdition) throws {
        let suite = "TaskTokenLimitTests.\(UUID().uuidString)"
        let store = try #require(UserDefaults(suiteName: suite))
        defer { store.removePersistentDomain(forName: suite) }

        for invalid in ["not-a-number", "0", false, 0.0, 0.25, -0.25, [0]] as [Any] {
            store.set(invalid, forKey: "taskTokenLimit")
            let state = AppState(store: store, edition: edition)
            #expect(state.taskTokenLimit == AppState.defaultTaskTokenLimit)
            #expect(store.object(forKey: "taskTokenLimit") == nil)
            #expect(state.brainEnvironment["FREEFALL_LIVE_MAX_TOKENS"] == nil)
        }
        store.set(0, forKey: "taskTokenLimit")
        let unlimited = AppState(store: store, edition: edition)
        #expect(unlimited.taskTokenLimit == 0)
        #expect(unlimited.brainEnvironment["FREEFALL_LIVE_MAX_TOKENS"] == "0")
    }

    @Test(arguments: [AppEdition.official, .openSource])
    func taskTokenLimitDefaultsTo250kPersistsSupportsUnlimitedAndExportsEnv(edition: AppEdition) throws {
        let suite = "TaskTokenLimitTests.\(UUID().uuidString)"
        let store = try #require(UserDefaults(suiteName: suite))
        defer { store.removePersistentDomain(forName: suite) }

        let state = AppState(store: store, edition: edition)
        var settingsApplied = 0
        state.applyBrainSettings = { settingsApplied += 1 }

        // Default is 250,000 tokens and untouched brainEnvironment has no override key.
        #expect(state.taskTokenLimit == 250_000)
        #expect(state.brainEnvironment["FREEFALL_LIVE_MAX_TOKENS"] == nil)
        #expect(AppState.taskTokenLimitOptions.map(\.tokens) == [250_000, 500_000, 1_000_000, 0])

        // Adjustable to 500K, 1M, and Unlimited (0).
        state.taskTokenLimit = 500_000
        #expect(state.taskTokenLimit == 500_000)
        #expect(state.brainEnvironment["FREEFALL_LIVE_MAX_TOKENS"] == "500000")
        #expect(settingsApplied == 1)

        state.taskTokenLimit = 1_000_000
        #expect(state.brainEnvironment["FREEFALL_LIVE_MAX_TOKENS"] == "1000000")
        #expect(settingsApplied == 2)

        state.taskTokenLimit = 0
        #expect(state.taskTokenLimit == 0)
        #expect(state.brainEnvironment["FREEFALL_LIVE_MAX_TOKENS"] == "0")
        #expect(settingsApplied == 3)

        // Passed through BrainLaunch.childEnvironment in both official and open-source editions.
        let childEnv = BrainLaunch.childEnvironment(
            base: [:],
            keys: [:],
            providerSpec: state.providerSpec,
            extraEnv: state.brainEnvironment,
            edition: edition
        )
        #expect(childEnv["FREEFALL_LIVE_MAX_TOKENS"] == "0")

        // Persisted across relaunch; invalid stored value falls back to 250,000.
        let reloaded = AppState(store: store, edition: edition)
        #expect(reloaded.taskTokenLimit == 0)
        #expect(reloaded.brainEnvironment["FREEFALL_LIVE_MAX_TOKENS"] == "0")

        store.set(-99, forKey: "taskTokenLimit")
        let normalized = AppState(store: store, edition: edition)
        #expect(normalized.taskTokenLimit == 250_000)

        // Changing taskTokenLimit while awaiting a checkpoint/confirmation reply (`turnProgress == .question`)
        // defers restarting the brain until the question/turn concludes so in-flight state is never wiped.
        var deferredApplies = 0
        normalized.applyBrainSettings = { deferredApplies += 1 }
        normalized.progress(.question)
        #expect(!normalized.canApplyTaskTokenLimitNow)
        normalized.taskTokenLimit = 1_000_000
        #expect(normalized.brainEnvironment["FREEFALL_LIVE_MAX_TOKENS"] == "1000000")
        #expect(deferredApplies == 0)

        normalized.progress(.idle)
        #expect(normalized.canApplyTaskTokenLimitNow)
        #expect(deferredApplies == 1)

        // Deferred apply also flushes cleanly after an active task finishes (`taskUpdated` + `label = .idle`),
        // even when `turnProgress` became `.idle` before `tasks` cleared `current`.
        normalized.status = .connected
        normalized.brainSession = "s-limit"
        normalized.label = .working
        normalized.taskUpdated(TaskUpdated(taskID: "1", state: "active", title: "长任务", notes: nil, origin: "user"))
        #expect(!normalized.canApplyTaskTokenLimitNow)

        normalized.taskTokenLimit = 500_000
        #expect(deferredApplies == 1)

        normalized.taskUpdated(TaskUpdated(taskID: "1", state: "stopped", title: "长任务", notes: nil, origin: "user"))
        #expect(deferredApplies == 1)  // `label` is still `.working`
        normalized.label = .idle
        #expect(normalized.canApplyTaskTokenLimitNow)
        #expect(deferredApplies == 2)
    }
}
