# Windows 端对齐单次任务 Token 上限设置与过程态失败反馈下线

macOS 端与共享 Python 快脑已将长任务资源护栏统一收敛为「单次任务 Token 上限」（默认 `250,000`，支持 `25 万 / 50 万 / 100 万 / 无限制`，解除原 64 步与 5 分钟固定截断，仅保留客观死循环停滞熔断），并下线未停任务的过程态单步失败前端展示与灵动岛拖动避让复位。为避免与开放中的 Windows 对标 PR 系列（`#780`、`#785`、`#788`、`#789`、`#790`）产生文件冲突，Windows 客户端 UI 侧改动排入紧随其合入后的下一批次。

## 待对齐范围

- **Windows 设置页（`clients/windows-app/ui` + `session_host.rs` / `bridge.py`）**：在通用操作设置中增加与 macOS 一致的「单次任务上限」选择器（`25 万 Token（默认） / 50 万 Token / 100 万 Token / 无限制`），持久化本地配置并在启动/重连 Python 服务时注入 `FREEFALL_LIVE_MAX_TOKENS`（任务执行中禁用切换）。
- **Windows 灵动岛过程反馈（`clients/windows-app/ui/app.js` + `bridge.py`）**：核对单步回执失败但任务未停止（脑端继续重规划/重试）时不在灵动岛或右上角弹出单步错误提示，仅在任务真正停止时于右上角展示停止原因，日志与历史照常记录。
- **Windows 灵动岛按显示器拖动与复位（`clients/windows-app`）**：在 `#785` / `#788` 合入后核对按显示器位置记忆、屏幕工作区钳位、右上角回答框避让及双击/`•••` 菜单「恢复默认位置」与 macOS 行为一致。

## 验证要求

- `tools/win_test.py` 跑通 `check-rust`、`check-tauri`、`check-node`（含 Playwright 设置页与灵动岛用例）及 `check-python`。
