import AppKit
import Foundation
import Testing
@testable import FreefallApp
@testable import FreefallClient
import FreefallCore

@MainActor
struct IslandDragRepositionTests {
    @Test func placementDefaultsToTopCenterAndPersistsPerDisplay() {
        let suite = "IslandDragRepositionTests.\(UUID().uuidString)"
        let store = UserDefaults(suiteName: suite)!
        defer { store.removePersistentDomain(forName: suite) }

        let visible = NSRect(x: 0, y: 40, width: 1440, height: 835)  // maxY = 875
        let size = CGSize(width: 412, height: 58)

        let placement = IslandPlacement(store: store)
        #expect(!placement.hasCustomOffset(for: "disp-a"))
        let defaultFrame = placement.frame(size: size, visible: visible, displayKey: "disp-a")
        #expect(defaultFrame == IslandPanel.position(size: size, visible: visible))

        // Dragged 240pt right and 120pt lower on disp-a.
        let dragged = NSRect(x: defaultFrame.minX + 240, y: defaultFrame.minY - 120, width: size.width, height: size.height)
        placement.save(frame: dragged, visible: visible, displayKey: "disp-a")
        #expect(placement.hasCustomOffset(for: "disp-a"))
        #expect(!placement.hasCustomOffset(for: "disp-b"))

        // Reload from UserDefaults -> preserved on disp-a, untouched on disp-b.
        let reloaded = IslandPlacement(store: store)
        #expect(reloaded.hasCustomOffset(for: "disp-a"))
        #expect(reloaded.frame(size: size, visible: visible, displayKey: "disp-a") == dragged)
        #expect(reloaded.frame(size: size, visible: visible, displayKey: "disp-b") == defaultFrame)

        // Reset restores default top-center.
        reloaded.reset(for: "disp-a")
        #expect(!reloaded.hasCustomOffset(for: "disp-a"))
        #expect(reloaded.frame(size: size, visible: visible, displayKey: "disp-a") == defaultFrame)
    }

    @Test func expandedPhaseAnchorsTopEdgeAndClampsOnSmallerDisplay() {
        let suite = "IslandDragRepositionTests.\(UUID().uuidString)"
        let store = UserDefaults(suiteName: suite)!
        defer { store.removePersistentDomain(forName: suite) }

        let visible = NSRect(x: 0, y: 0, width: 1600, height: 1000)
        let pill = CGSize(width: 412, height: 58)
        let expandedPill = CGSize(width: 468, height: 98)

        let placement = IslandPlacement(store: store)
        let dragged = NSRect(x: 900, y: 742, width: pill.width, height: pill.height)  // maxY = 800 -> topInset = 200
        placement.save(frame: dragged, visible: visible, displayKey: "disp-1")

        let expanded = placement.frame(size: expandedPill, visible: visible, displayKey: "disp-1")
        #expect(expanded.maxY == 800)  // top edge anchored where user placed the pill
        #expect(CommandBox.fits(expanded, in: visible))

        // Shrinking display clamps fully inside the smaller screen without losing the window.
        let small = NSRect(x: 0, y: 25, width: 900, height: 600)
        let clamped = placement.frame(size: expandedPill, visible: small, displayKey: "disp-1")
        #expect(CommandBox.fits(clamped, in: small))
    }

    @Test func draggingNearDefaultTopCenterSnapsBackToDefault() {
        let suite = "IslandDragRepositionTests.\(UUID().uuidString)"
        let store = UserDefaults(suiteName: suite)!
        defer { store.removePersistentDomain(forName: suite) }

        let visible = NSRect(x: 0, y: 0, width: 1440, height: 900)
        let size = CGSize(width: 412, height: 58)
        let defaultFrame = IslandPanel.position(size: size, visible: visible)

        let placement = IslandPlacement(store: store)
        let far = NSRect(x: defaultFrame.minX + 180, y: defaultFrame.minY - 80, width: size.width, height: size.height)
        placement.save(frame: far, visible: visible, displayKey: "main")
        #expect(placement.hasCustomOffset(for: "main"))

        // Releasing within 8pt of top-center clears the custom offset.
        let nearDefault = NSRect(x: defaultFrame.minX + 4, y: defaultFrame.minY - 5, width: size.width, height: size.height)
        placement.save(frame: nearDefault, visible: visible, displayKey: "main")
        #expect(!placement.hasCustomOffset(for: "main"))
        #expect(placement.frame(size: size, visible: visible, displayKey: "main") == defaultFrame)
    }

    @Test func oddWidthDisplayPreservesTheReleasedOriginAndSnapsAtEightPoints() {
        let suite = "IslandDragRepositionTests.\(UUID().uuidString)"
        let store = UserDefaults(suiteName: suite)!
        defer { store.removePersistentDomain(forName: suite) }
        let visible = NSRect(x: 0, y: 0, width: 1441, height: 900)
        let size = CGSize(width: 412, height: 58)
        let placement = IslandPlacement(store: store)
        let anchor = placement.frame(size: size, visible: visible, displayKey: "main")
        let moved = anchor.offsetBy(dx: 90, dy: -50)
        placement.save(frame: moved, visible: visible, displayKey: "main")
        let reloaded = IslandPlacement(store: store)
        #expect(reloaded.frame(size: size, visible: visible, displayKey: "main") == moved)

        reloaded.save(frame: anchor.offsetBy(dx: 8, dy: 0), visible: visible, displayKey: "main")
        #expect(!reloaded.hasCustomOffset(for: "main"))
    }

    @Test func cornerAnswerDodgesCustomDraggedTopRightIslandAndMenuShowsReset() {
        let suite = "IslandDragRepositionTests.\(UUID().uuidString)"
        let store = UserDefaults(suiteName: suite)!
        defer { store.removePersistentDomain(forName: suite) }

        let visible = NSRect(x: 0, y: 0, width: 1440, height: 900)
        let pillSize = CGSize(width: 412, height: 58)
        let cornerSize = CGSize(width: 380, height: 150)

        let draggedTopRight = NSRect(x: visible.maxX - pillSize.width - 16,
                                     y: visible.maxY - 12 - pillSize.height,
                                     width: pillSize.width, height: pillSize.height)
        let cornerRect = CornerAnswerPanel.position(size: cornerSize, visible: visible, pill: draggedTopRight)
        #expect(!cornerRect.intersects(draggedTopRight.insetBy(dx: -8, dy: -8)))
        #expect(cornerRect.maxY <= draggedTopRight.minY - 12)
        #expect(CommandBox.fits(cornerRect, in: visible))

        let state = AppState(store: store, edition: .official)
        let island = IslandSession(state: state)
        #expect(!AgentIsland(session: island).moreMenuSections.flatMap(\.items).contains { $0.id == "reset-position" })
        island.updateCustomPosition(true)
        #expect(AgentIsland(session: island).moreMenuSections.flatMap(\.items).contains { $0.id == "reset-position" })
    }

    @Test func draggedIslandLeavesApprovalControlsVisibleWhenTheCardCannotFitBelow() {
        let visible = NSRect(x: -1280, y: 20, width: 1280, height: 560)
        let pill = NSRect(x: -428, y: 255, width: 412, height: 58)
        let size = IslandPhase.approval.size
        let card = CornerAnswerPanel.position(size: size, visible: visible, pill: pill)
        #expect(visible.contains(card))
        #expect(card.size == size)
        #expect(card.maxX <= pill.minX - 12)
    }

    @Test func narrowDisplayCanPlaceTheAnswerAboveTheDraggedIsland() {
        let visible = NSRect(x: 32, y: -560, width: 720, height: 560)
        let pill = NSRect(x: 324, y: -345, width: 412, height: 58)
        let size = IslandPhase.reply.size
        let card = CornerAnswerPanel.position(size: size, visible: visible, pill: pill)
        #expect(visible.contains(card))
        #expect(card.size == size)
        #expect(card.minY >= pill.maxY + 12)
    }

    @Test func draggingPanelSuppressesPausedAutoDismissTimer() {
        let suite = "IslandDragRepositionTests.\(UUID().uuidString)"
        let store = UserDefaults(suiteName: suite)!
        defer { store.removePersistentDomain(forName: suite) }

        let state = AppState(store: store, edition: .official)
        state.onboarded = true
        state.raixisStatus = .signedIn(RaixisAccount.Profile(
            email: "u@example.com", displayName: "User", credits: 100,
            realtimeAvailable: true, stardiveAvailable: true
        ))
        state.consent = Disclosure.Consent(accepted: Set(state.recipients(includeLive: true)))
        state.readPermissions = { .init(screenRecording: true, accessibility: true, microphone: .allowed) }
        state.recordReadiness = { _ in }
        state.startAudioWatch = { _ in { } }

        let island = IslandSession(state: state)
        island.send(.invoke)
        island.toggleLive()
        #expect(island.phase == .listening)
        #expect(!island.isTimeoutSuppressed)

        island.setPanelDragging(true)
        #expect(island.isTimeoutSuppressed)

        island.setPanelDragging(false)
        #expect(!island.isTimeoutSuppressed)
    }

    @Test func transitioningToTypingMidDragEndsDragCleanlyWithoutWedgingPanel() {
        let suite = "IslandDragRepositionTests.\(UUID().uuidString)"
        let store = UserDefaults(suiteName: suite)!
        defer { store.removePersistentDomain(forName: suite) }

        let state = AppState(store: store, edition: .official)
        state.onboarded = true
        state.raixisStatus = .signedIn(RaixisAccount.Profile(
            email: "u@example.com", displayName: "User", credits: 100,
            realtimeAvailable: true, stardiveAvailable: true
        ))
        state.consent = Disclosure.Consent(accepted: Set(state.recipients(includeLive: true)))
        state.readPermissions = { .init(screenRecording: true, accessibility: true, microphone: .allowed) }
        state.recordReadiness = { _ in }
        state.startAudioWatch = { _ in { } }

        let island = IslandSession(state: state)
        let panel = IslandPanel(session: island)
        defer { panel.orderOut(nil) }

        island.send(.invoke)
        island.toggleLive()
        #expect(island.phase == .listening)

        island.dragBegin?()
        #expect(island.isPanelDragging)

        // Switching to typing mid-drag must end the active drag cleanly and resize for typing.
        island.send(.edit)
        #expect(island.phase == .typing)
        #expect(!island.isPanelDragging)
    }
}
