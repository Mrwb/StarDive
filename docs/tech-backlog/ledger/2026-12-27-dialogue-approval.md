# macOS 对话授权

黑色灵动岛继续接收语音输入，右上角只呈现本次需要核对的动作和对象。右侧历史记录不接收审批。授权问题不显示同意、拒绝、可视倒计时或点击提示。普通消歧问题可以保留选项。普通消息发送策略、任务归属、共享范围、目标复核和物理接管规则原样保留。

## 操作边界

- 已有实时语音请求沿用原请求编号、有效期和提问后麦克风序号。只有当前用户的完整终稿可以作为回答，客户端复核后才会回复。点击、键盘、辅助功能和程序调用都不能在灵动岛上批准操作。
- 千问快脑通过现有对话提问，保留一次性确认凭据、原有文字回复、原生音频回答和执行前目标复核。去掉授权选项，不对历史回答授予执行能力。
- 旧请求若只允许手动点击，或当前通道无法验证语音，客户端拒绝该次请求并提示用户在原应用完成。禁止代用户确认。

## 验证

- Swift 的 CornerOutputTests、IslandSessionTests、HeadlessLiveTests、ListeningAudioWatchTests 和 HighRiskKeyboardAndTimeoutTests 覆盖只读展示、停止、旧请求、音频证据及无法核验时的拒绝。
- Python 的 test_control_authorization、test_ark_live 和 test_skydive_gate_convergence 覆盖自然口头回答、改口、过期语音、目标变化和单次派发。test_user_action_policy 保留普通发送无需额外授权的用例。
- 本机尚未用真实麦克风验证多轮确认。模拟测试不构成真实付款、删除或发送。
