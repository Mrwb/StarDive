import AppKit
import FreefallClient
import FreefallCore
import SwiftUI

/// A second view of the same live session, not a replayable history entry.
/// Only the current local approval payload has decision controls.
struct CornerAnswer: View {
    @ObservedObject var session: IslandSession
    @ObservedObject var state: AppState
    @Environment(\.onboardingStatic) private var still
    @FocusState private var declineFocused: Bool
    @ViewState private var copiedReply = false

    init(session: IslandSession) {
        self.session = session
        self.state = session.state
    }

    private var phase: IslandPhase { session.corner?.phase ?? .hidden }
    private var message: String {
        if case .text(let body) = session.corner?.content { return body }
        return ""
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 12, style: .continuous)
        Group {
            if case .approval(let decision) = session.corner?.content {
                decisionView(decision)
            } else if phase == .reply || phase == .problem {
                VStack(alignment: .leading, spacing: 8) {
                    header
                    Rectangle().fill(P.hairline).frame(height: 1)
                    if phase == .reply, let surface = state.surfaceStore.ephemeralSurface {
                        ScrollView {
                            SurfaceView(entry: surface, store: state.surfaceStore)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(.top, 2)
                                .padding(.bottom, 6)
                        }
                        .scrollBounceBehavior(.basedOnSize)
                    } else {
                        reading
                    }
                    if phase == .reply && state.surfaceStore.ephemeralSurface == nil && !state.questionOptions.isEmpty {
                        questionOptionRow
                    }
                    if phase == .problem {
                        problemActions
                    }
                }
            }
        }
        .padding(.horizontal, 16).padding(.vertical, 12)
        .frame(width: session.cornerSize.width, height: session.cornerSize.height)
        .background(P.surface, in: shape)
        .overlay(shape.strokeBorder(phase == .approval ? P.hold : P.hairlineStrong, lineWidth: 1))
        .clipShape(shape)
        .foregroundStyle(P.ink).tint(P.accent)
        .onHover { inside in
            session.hover(inside)
            if case .approval(let decision) = session.corner?.content, state.overlay.model.confirm?.start == decision.start {
                state.overlay.model.hoverConfirm(inside)
            }
        }
        .onMoveCommand { direction in
            guard phase == .approval else { return }
            if direction == .left { session.send(.biasLeft) }
            else if direction == .right { session.send(.biasRight) }
        }
        .onExitCommand {
            if case .approval(let decision) = session.corner?.content { state.decline(decision) }
            else { session.closeCorner() }
        }
    }

    private var header: some View {
        HStack(spacing: 8) {
            if phase == .problem {
                Label(state.needsRaixisSignIn ? tr("登录锐识账号", "Sign in to Raixis") : tr("需要你处理", "Needs attention"),
                      systemImage: "exclamationmark.circle")
                    .foregroundStyle(P.danger)
            } else {
                SeedWordmark(size: 13)
                if state.turnProgress == .question {
                    Text(tr("等你回答", "Waiting for your answer")).font(T.caption).foregroundStyle(P.ink2)
                }
            }
            Spacer(minLength: 0)
            if phase == .reply && state.surfaceStore.ephemeralSurface == nil {
                if let note = state.answerNote ?? state.liveConfirmationNote {
                    Text(note).font(T.caption).foregroundStyle(P.ink2).lineLimit(1)
                }
                if state.turnProgress == .question && state.questionOptions.isEmpty {
                    Button(tr("回答", "Answer")) { session.send(.edit) }
                        .buttonStyle(SeedActionLink())
                }
                Button {
                    copiedReply = state.copyAnswer()
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.8) { copiedReply = false }
                } label: {
                    Label(copiedReply ? tr("已复制", "Copied") : tr("复制", "Copy"),
                          systemImage: copiedReply ? "checkmark" : "doc.on.doc")
                        .font(T.label)
                        .foregroundStyle(copiedReply ? P.success : P.ink2)
                }
                .buttonStyle(.plain)
                .accessibilityLabel(copiedReply ? tr("已复制", "Copied") : tr("复制", "Copy"))
                .help(copiedReply ? tr("已复制", "Copied") : tr("复制", "Copy"))
            }
            Button { session.closeCorner() } label: {
                Image(systemName: "xmark").font(.system(size: 14, weight: .medium))
            }
            .buttonStyle(SeedIconButton(size: 28))
            .accessibilityLabel(tr("收起", "Dismiss"))
        }
        .font(T.headline)
    }

    private var reading: some View {
        ScrollView {
            Group {
                if case .outline(let title, let items, _) = session.corner?.content {
                    VStack(alignment: .leading, spacing: 6) {
                        if !title.isEmpty {
                            Text(title).font(T.headline).foregroundStyle(P.ink)
                        }
                        ForEach(Array(items.enumerated()), id: \.offset) { idx, line in
                            HStack(alignment: .firstTextBaseline, spacing: 8) {
                                Circle().fill(P.accent).frame(width: 5, height: 5)
                                Text(line).font(.system(size: 13.5)).lineSpacing(3).foregroundStyle(P.ink)
                            }
                            .transition(Theme.Motion.reduce ? .identity : .opacity.combined(with: .move(edge: .bottom)))
                            .id("\(idx)-\(line)")
                        }
                    }
                    .animation(Theme.Motion.reduce ? nil : .spring(response: 0.30, dampingFraction: 0.82), value: items.count)
                } else if phase == .reply {
                    AnswerBody(message)
                } else {
                    Text(message).font(.system(size: 14)).lineSpacing(4)
                }
            }
            .textSelection(.enabled)
            .fixedSize(horizontal: false, vertical: true).frame(maxWidth: .infinity, alignment: .leading)
            .padding(.top, 2)
            .padding(.bottom, phase == .reply && state.questionOptions.isEmpty ? 16 : 2)
        }
        .scrollBounceBehavior(.basedOnSize)
        .overlay(alignment: .bottom) {
            if phase == .reply && state.questionOptions.isEmpty && session.cornerSize.height >= IslandPhase.reply.size.height - 2 {
                LinearGradient(colors: [P.surface.opacity(0), P.surface], startPoint: .top, endPoint: .bottom)
                    .frame(height: 18)
                    .allowsHitTesting(false)
            }
        }
    }

    private var questionOptionRow: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(state.questionOptions, id: \.self) { option in
                    Button {
                        state.chooseQuestionOption(option)
                    } label: {
                        Text(option)
                            .font(T.headline)
                            .lineLimit(1)
                            .foregroundStyle(P.ink)
                            .padding(.horizontal, 12)
                            .frame(height: 30)
                            .background(P.surfaceSunken, in: Capsule())
                            .overlay(Capsule().strokeBorder(P.accent.opacity(0.45), lineWidth: 1))
                            .contentShape(Capsule())
                    }
                    .buttonStyle(.plain)
                    .help(option)
                }
            }
        }
        .frame(height: 32)
        .accessibilityElement(children: .contain)
    }

    private var problemActions: some View {
        HStack(spacing: 10) {
            if state.needsRaixisSignIn {
                switch state.raixisStatus {
                case .signingIn:
                    if !still { ProgressView().controlSize(.small) }
                    Button(tr("取消", "Cancel")) { state.cancelRaixisSignIn() }
                        .buttonStyle(SeedActionLink())
                    Button(tr("账号设置", "Account settings")) { state.showSettings(.models) }
                        .buttonStyle(SeedActionLink())
                case .failed:
                    Button(tr("重试登录锐识账号", "Retry Raixis sign-in")) { state.signInRaixis() }
                        .buttonStyle(SeedPrimaryButton())
                    Button(tr("刷新", "Refresh")) { state.refreshRaixisAccount(showError: true) }
                        .buttonStyle(SeedActionLink())
                    Button(tr("账号设置", "Account settings")) { state.showSettings(.models) }
                        .buttonStyle(SeedActionLink())
                case .signedOut, .unchecked, .signedIn:
                    Button(tr("登录锐识账号", "Sign in with Raixis")) { state.signInRaixis() }
                        .buttonStyle(SeedPrimaryButton())
                    Button(tr("账号设置", "Account settings")) { state.showSettings(.models) }
                        .buttonStyle(SeedActionLink())
                }
                Spacer(minLength: 0)
            } else if state.needsScreenPermissionHelp {
                Button(tr("重新检测", "Check again")) { state.recheckScreenAccess() }
                    .buttonStyle(SeedPrimaryButton())
                    .disabled(state.resettingPermission || state.canStop)
                Button(tr("检查录屏权限", "Check Screen Recording")) { state.showSettings(.privacy) }
                    .buttonStyle(SeedActionLink())
                Spacer(minLength: 0)
            } else {
                if state.needsTarget {
                    Button(tr("选择应用…", "Choose app…")) { state.showSettings(.privacy) }
                        .buttonStyle(SeedPrimaryButton())
                } else if state.offersReconnect {
                    Button(tr("重新连接", "Reconnect")) { state.retryArkAccess() }
                        .buttonStyle(SeedPrimaryButton())
                } else if state.canRetryLastRequest {
                    Button(tr("重试上次指令", "Retry request")) { state.retryLastFailedRequest() }
                        .buttonStyle(SeedPrimaryButton())
                }
                Button(tr("查看设置", "Settings")) {
                    state.showSettings(state.problemSettingsPane)
                }
                .buttonStyle(SeedActionLink())
                Spacer(minLength: 0)
                if state.status == .connecting {
                    Text(tr("正在连接", "Connecting")).font(T.caption).foregroundStyle(P.hold).fixedSize()
                } else {
                    Button(tr("反馈此问题", "Report issue")) {
                        state.showFeedback(UserFeedback.Context(
                            source: .problem,
                            prefilledTitle: tr("桌面任务遇到问题", "Desktop task issue"),
                            prefilledProblem: state.answerIsProblem ? state.answer : nil,
                            prefilledMode: state.mode.rawValue
                        ))
                    }
                    .buttonStyle(SeedActionLink())
                }
            }
        }
    }

    private func decisionView(_ decision: BuddyModel.Confirm) -> some View {
        let reduce = Theme.Motion.reduce
        let spoken = state.live && decision.voice
        let declineLean = session.decisionBias == .decline
        let allowLean = session.decisionBias == .allow
        let jelly: Animation? = reduce ? nil : .spring(response: 0.28, dampingFraction: 0.62)
        return VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Text(tr("请你决定", "Your decision")).font(T.headline)
                    .foregroundStyle(P.hold)
                    .padding(.horizontal, 8).padding(.vertical, 3)
                    .background(P.warning, in: Capsule())
                Spacer()
                TimelineView(.periodic(from: .now, by: 0.25)) { _ in
                    let (remaining, paused) = decision.countdown(at: BuddyModel.now)
                    let seconds = Int(remaining.rounded(.up))
                    Text(!paused
                         ? tr("\(seconds) 秒后自动拒绝", "Auto-decline in \(seconds) s")
                         : tr("已暂停，剩余 \(seconds) 秒", "Paused, \(seconds) s left"))
                        .monospacedDigit().font(T.callout).foregroundStyle(P.hold)
                        .accessibilityLabel(BuddyModel.Confirm.spokenCountdown(remaining: remaining, paused: paused))
                }
                Button { session.send(.stop) } label: {
                    Text(tr("停止", "Stop")).font(T.caption).foregroundStyle(P.danger)
                        .padding(.horizontal, 8).frame(height: 24)
                        .background(P.negative, in: Capsule())
                }
                .buttonStyle(.plain)
                .help(tr("停止当前任务。连按两次 Esc 可同时暂停聆听", "Stop this task. Press Esc twice to also pause listening."))
                .accessibilityLabel(tr("停止任务", "Stop task"))
            }
            ScrollView {
                Text(decision.summary).font(.system(size: 16.5, weight: .semibold)).lineSpacing(4.5)
                    .frame(maxWidth: .infinity, alignment: .leading).fixedSize(horizontal: false, vertical: true)
                    .padding(.bottom, 14)
            }
            .scrollBounceBehavior(.basedOnSize)
            .overlay(alignment: .bottom) {
                if session.cornerSize.height >= IslandPhase.approval.size.height - 2 {
                    LinearGradient(colors: [P.surface.opacity(0), P.surface], startPoint: .top, endPoint: .bottom)
                        .frame(height: 16)
                        .allowsHitTesting(false)
                }
            }
            if state.live && !decision.voice {
                Text(tr("这次操作不支持语音确认", "Voice confirmation is unavailable for this action"))
                    .font(T.callout).foregroundStyle(P.ink2)
            }
            HStack(spacing: 10) {
                if spoken {
                    if state.menuBarMicWarning != nil {
                        Label(tr("未收到声音", "No microphone audio"), systemImage: "mic.slash.fill")
                            .font(T.headline).foregroundStyle(P.danger)
                    } else {
                        HStack(spacing: 8) {
                            Image(systemName: "mic.fill").foregroundStyle(P.success)
                            Text(tr("说「允许本次」或「拒绝」", "Say “allow once” or “reject”"))
                                .font(.system(size: 15, weight: .medium)).foregroundStyle(P.ink)
                        }
                        .accessibilityElement(children: .combine)
                    }
                    Spacer(minLength: 0)
                }
                Button { state.decline(decision) } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .semibold))
                        if !spoken { Text(tr("拒绝", "Decline")).font(T.headline) }
                    }
                    .frame(maxWidth: .infinity).frame(width: spoken ? 36 : nil, height: 36)
                    .foregroundStyle(declineLean ? P.danger : P.ink)
                    .background(declineLean ? P.negative : P.surfaceSunken, in: RoundedRectangle(cornerRadius: 11, style: .continuous))
                    .overlay(RoundedRectangle(cornerRadius: 11, style: .continuous)
                        .strokeBorder(declineLean ? P.danger : P.hairlineStrong, lineWidth: declineLean ? 1.5 : 0.75))
                }
                .buttonStyle(.plain)
                .accessibilityLabel(tr("拒绝", "Decline")).help(tr("拒绝", "Decline"))
                .scaleEffect(reduce ? 1 : (declineLean ? 1.03 : allowLean ? 0.97 : 1))
                .offset(x: reduce ? 0 : (declineLean ? -2 : 0))
                .onHover { inside in session.send(inside ? .biasLeft : .clearBias) }
                .focusable().focused($declineFocused)
                .onChange(of: session.decisionFocusRequest) { _, _ in declineFocused = true }

                Button {
                    let kind = NSApp.currentEvent?.type
                    state.approve(decision, source: kind == .keyDown || kind == .keyUp ? .key : .click)
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "checkmark").font(.system(size: 12, weight: .bold))
                        if !spoken { Text(tr("允许本次", "Allow once")).font(T.headline) }
                    }
                    .frame(maxWidth: .infinity).frame(width: spoken ? 36 : nil, height: 36)
                    .foregroundStyle(.white)
                    .background(P.brand, in: RoundedRectangle(cornerRadius: 11, style: .continuous))
                    .overlay(RoundedRectangle(cornerRadius: 11, style: .continuous)
                        .strokeBorder(allowLean ? Color.white.opacity(0.65) : .clear, lineWidth: 1.5))
                }
                .buttonStyle(.plain)
                .accessibilityLabel(tr("允许本次", "Allow once")).help(tr("允许本次", "Allow once"))
                .scaleEffect(reduce ? 1 : (allowLean ? 1.035 : declineLean ? 0.97 : 1))
                .offset(x: reduce ? 0 : (allowLean ? 2 : 0))
                .onHover { inside in session.send(inside ? .biasRight : .clearBias) }
            }
            .animation(jelly, value: session.decisionBias)
        }
        .id(decision.start)
        .accessibilityElement(children: .contain)
        .accessibilityAction(named: tr("允许本次", "Allow once")) { state.approve(decision, source: .accessibility) }
        .accessibilityAction(named: tr("拒绝", "Decline")) { state.decline(decision) }
    }
}
