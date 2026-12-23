<div align="center">

# Agora

**让 Claude Code、Codex、Hermes 与外部 GUI IDE（Cursor / Antigravity / WorkBuddy）坐进同一个群聊室协作的跨平台桌面工作台 — 原生 Git Worktree、Auto-Fix 闭环、独立产物库与 E2EE 跨机 P2P 组网。**

[English](./README.md) | [简体中文](./README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/License-MIT-orange.svg)](./LICENSE)
[![Tauri v2](https://img.shields.io/badge/Tauri-v2-blue.svg)](https://v2.tauri.app/)
[![Rust](https://img.shields.io/badge/Rust-Core-dea584.svg)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#快速上手)

</div>

---

## 为什么做 Agora？

大多数 AI 编程工具要么把你锁死在单一厂商的对话框里，要么只是多开彼此隔离的单 Agent 线程。**Agora** 让本机已有的 CLI、外部 GUI IDE、甚至另一台电脑上的算力，都像真实研发团队一样**在同一个群聊房间里协作、评审、接力与交付**：

| 能力维度 | 单 IDE 内置 Agent | 多开线程工作台（如 Raycast Agents） | **Agora** |
| :--- | :---: | :---: | :---: |
| 异构多 Agent `@mention` 群聊协作与 `/blind` 盲审 | — | 各自独立线程 | **原生支持** |
| 拉外部 GUI IDE（Cursor / Antigravity / Claude Desktop / WorkBuddy）进群 | — | 仅限 CLI | **零端口 MCP 桥接** |
| Windows + macOS + Linux 全平台 | 视软件而定 | 仅 macOS | **全三平台** |
| 自带已有订阅（BYOS，不经第三方中转加价） | — | 支持 | **支持** |
| Git Worktree + 零污染本地快照回滚 + Auto-Fix 验证闭环 | 部分 | 支持 | **原生闭环** |
| 无服务器 E2EE 跨机 P2P 组网（局域网 + `iroh` 打洞 + 自建中继） | — | 云端规划中 | **开箱内置** |

---

## 核心特性

### 1. 多 Agent 群聊协作与精准上下文控流
- **全形态成员接入**：同一工作区自由混编本机 CLI（`Hermes`、`Claude Code`、`Codex`、`Gemini CLI`、`OpenCode`、`Aider`）、外部 GUI IDE（`--mcp-bridge` 零端口反连）与 OpenAI 兼容 HTTP API（`DeepSeek`、`OpenRouter`、`Ollama`）。
- **主导模式 / 平等模式 + 安全护栏**：随时切换主导派活审批（`DispatchPlan`）与平等 `@` 协作；支持实时调节自动协作轮数（`0..50`）、全员或单成员严格审查、`/blind` 独立盲审与 A/B/C `@human` 决策卡。
- **默认排队续跑 + 并发游标零跳漏**：Agent 执行中发补充消息绝不粗暴强杀；每个成员维护独立 `delivered_seq` 增量游标省 Token，半路加入的新成员自动获得透明可编辑的「房间背景纪要」与按需历史检索。
- **双超时熔断保护**：5 分钟无响应假死熔断 + 可配单轮总时长上限（10 / 30 / 60 分钟），中止或超时均自动保留已产出内容并标注「已中断」。

### 2. Git 安全隔离、变更审查与 Auto-Fix 闭环
- **主目录直连 ⇄ Worktree 隔离无缝切换**：直连改代码前自动生成零污染本地 Git-Ref 检查点（`refs/agora/checkpoints/...`），支持整库回滚与单文件撤销；需要并行开发时可一键为单成员开启隔离 Worktree（自动拷贝 `.env` + 无副作用 `git merge-tree` 冲突预检）。
- **批量审查草稿 + 本地验证 Auto-Fix**：点击 Diff 改动行暂存审查意见并一键打包回抛；自动探测项目验证命令（`cargo test` / `npm run build` / `pytest`），失败时一键将报错尾部与变更文件派发给指定 `@agent` 修复，并支持开启上限可控的**自动复检（1~3 轮）**。
- **一键跨 Agent 交叉审查**：在变更审查栏一键请房间内另一位成员独立审查本次 Diff。

### 3. 独立房间产物库（Artifacts）与富文本渲染
- **独立持久化产物库**：悬停任意 Agent 回复一键「收为产物」，将架构方案、GFM 表格、Mermaid 流程图或脚本沉淀到右侧「产物」Tab，**清空聊天记录不会丢失产物**。
- **多版本迭代与宽屏阅读器**：支持引用产物回群聊继续修改并自动追加 `v2/v3` 新版本、版本切换、导出 `.md`、一键设为房间钉选背景。

### 4. 无服务器 E2EE 跨机 P2P 组网（像输码直连一样简单）
- **一条口令跨网直连（`agora://v1/...`）**：无需公网 IP、无需端口映射、无需购买云服务器，复制粘贴邀请口令即可连接另一台电脑。
- **四模自动选路（`auto` / `iroh` / `relay` / `lan`）**：优先局域网直连 → 内置 Rust **`iroh` QUIC P2P 打洞** → 可选轻量自建 **`agora-relay`**（应用层 **X25519 + HKDF-SHA256 + ChaCha20-Poly1305** 端到端加密，支持 WSS 与 HTTPS 长轮询）。
- **跨机 Skill 哈希同步与分布式 MCP 网关**：跨机对比/拉取/推送技能库，按白名单远程原地调用对端 MCP 工具（API Key 永不离开原机器）。

### 5. 本地优先合规、中英文双语与可观测性
- **内置设置中心（`Ctrl+,`）**：支持**简体中文 / English** 即时无刷新切换、4 套精选主题（暖色 / 亮白 / 暗黑 / 多巴胺）与 Auto-Fix 轮数上限配置。
- **房间级「仅限本机」合规锁（`local_only`）**：一键拦截敏感项目的跨机派活、Skill 同步与 MCP 转发。
- **应用内日志抽屉（`Ctrl+\``）**：全链路操作/系统/报错时间线、按天轮转脱敏 JSONL 磁盘日志与一键导出脱敏诊断包。

---

## 快速上手

### 方式一：直接下载安装包
前往 [GitHub Releases](https://github.com/longjiecao/agora/releases) 下载对应平台产物：
- **Windows**：直接双击运行 `agora-desktop.exe`。
- **macOS（Apple Silicon & Intel）**：打开 `.dmg` 将 `Agora.app` 拖入 `/Applications`，然后执行一行命令移除浏览器下载隔离标记（待后续接入 Apple Developer 公证后即可免此步）：
  ```bash
  xattr -cr /Applications/Agora.app
  ```

### 方式二：接入外部 GUI IDE（零端口 MCP）
在 Agora 左侧栏点击已探测到的 IDE 旁边的插头图标即可一键注入；也可手动添加到 IDE 的 MCP 配置中：

```json
{
  "mcpServers": {
    "agora": {
      "command": "/path/to/agora-desktop",
      "args": ["--mcp-bridge", "--handle", "cursor"]
    }
  }
}
```

### 方式三：从源码编译

```bash
# 安装前端依赖
npm ci

# 运行 Rust 核心全量单测（含 iroh P2P 与 E2EE 用例）
cargo test -p agora-core --features iroh-mesh

# 检查全工作区编译
cargo check --workspace

# 编译桌面端可执行文件
npx tauri build --no-bundle
```

> **macOS / Linux 编译提示**：如果根目录存在指向 Windows GNU 的 `rust-toolchain.toml`，请先执行 `rustup override set stable` 或移除该文件后再编译。

---

## 安全与开源协议

- 本地优先威胁模型、端到端加密协议与漏洞反馈渠道见 [SECURITY.md](./SECURITY.md)。
- 参与贡献指南见 [CONTRIBUTING.md](./CONTRIBUTING.md)。
- 本项目基于 [MIT License](./LICENSE) 开源。
