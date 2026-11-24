# MGI-Mind

**[English](README.md)** | **[Русский](README.ru.md)** | **[中文](README.zh.md)**

**[最新版本：v2.10.0](https://github.com/madgodinc/mgi-mind/releases/tag/v2.10.0)** · **[CHANGELOG](CHANGELOG.md)** · **[Discussions](https://github.com/madgodinc/mgi-mind/discussions)** · **[Issues](https://github.com/madgodinc/mgi-mind/issues)** · **[Contributing](CONTRIBUTING.md)**

<p align="center">
  <a href="https://mcprush.com/madgodinc/mgi-mind-mcp"><img width="380" height="200" src="https://mcprush.com/badge/mgi-mind-mcp/card.svg" alt="MGI-Mind MCP server" loading="lazy" /></a>
  <a href="https://glama.ai/mcp/servers/madgodinc/mgi-mind"><img src="https://glama.ai/mcp/servers/madgodinc/mgi-mind/badges/score.svg" alt="madgodinc/mgi-mind MCP server" loading="lazy" /></a>
</p>

面向 AI 助手的本地长期记忆。一个 Rust 程序，本地 Qdrant 向量数据库，本地
ONNX 模型。通过 MCP 协议，Claude Code 等助手可以自己读写记忆。同时也是一个普通的
CLI 工具。

```
你：  部署服务器地址是什么来着？

助手（调用 mind_search "部署服务器"）：
  -> "部署服务器 10.0.0.5:8080，SSH 用 deploy@，密钥在 vault 里"  (source: infra.md)

你：  好的，谢了
```

数据不离开本机：嵌入、检索、重排、vault 全部本地运行。无云端账号、无 API
密钥、无遥测。

---

## 目录

- [它是什么](#它是什么)
  - [有效性模型](#有效性模型)
- [为什么用它](#为什么用它)
- [快速开始](#快速开始)
- [使用方式](#使用方式)
- [工作原理](#工作原理)
- [命令参考](#命令参考)
- [配置](#配置)
- [语言与重排器](#语言与重排器)
- [更换嵌入模型](#更换嵌入模型)
- [故障排查](#故障排查)
- [安全](#安全)
- [状态与审计](#状态与审计)
- [项目结构](#项目结构)
- [许可证](#许可证)

## 它是什么

MGI-Mind 位于你与助手之间。助手在对话中写下简短笔记（"记忆"）和事实，并在需要时
按语义把相关内容取回来。

侧重检索，不只是存储：

- **混合检索。** 每条记忆同时以两种向量存储：稠密向量
  (multilingual-e5-base, 768 维) 表达语义，稀疏 TF-IDF（BM25 风格）向量
  表达精确词项。一次查询同时跑两路，并用 Reciprocal Rank Fusion 合并。
  "服务器盒子" 通过稠密路找到 "deploy host"；`fossilize_replay`
  通过稀疏路找到唯一包含该词项的笔记。
- **交叉编码器重排。** 融合后的候选会被 bge-reranker-base 重新评分，
  它把查询与段落一起读，比单纯比较向量更准。默认开启，英文优化；关于其他
  语言上的权衡，见 [语言与重排器](#语言与重排器)。
- **一个常驻进程。** `mgimind mcp` 本身就是 MCP 服务器：整个会话期间保持
  运行，模型加载一次后常驻内存，一次查询是毫秒级而不是每次重新加载模型。

围绕检索还有一个用于结构化事实的知识图谱、按助手区分的会话日志（用于跨会话
连续性）、以及只在终端使用的加密 vault（用于秘密）。

### 有效性模型

混合检索是标配，大多数记忆工具都有某种版本。更难找到的是什么东西能防止
存储在积累旧的、矛盾的或自我强化的信念时变得僵化。以下这些大多自动
运行：

- **决斗规则。** 当一个新事实与同一 subject 和 predicate 下的已有事实
  矛盾时，第二次写入会针对第一次来解决，而不是堆出第二个"真相"。根基
  深的事实（dependants 多、确认多、存在时间长）会守住；一个足够强的新
  事实会把它翻转，并把失败者压到隐藏的 `stale` 状态；边缘情况会被标记
  为 contested 或分流到隔离区。确认计数是实时累积的：重新写入同一个
  三元组会提高它自己的 `confirmations_count`，所以一个被确认过几次的
  事实能扛住一次新的矛盾（变成 contested，而不是被翻转），而一个没被
  确认过的年轻事实依然像以前一样容易被翻转。`dependants` 目前仍然只来
  自一次性的 `migrate-v14 dependants --apply` 回填，没有实现成本低的
  实时产生方式（那意味着每次写入都要遍历图）。没有任何东西被删除，
  所以审计日志保留着失败者；重新提出的 `stale` 失败者会针对当前生效的
  事实打一场公平的新决斗，并保留它自己原来的 `created_at` 和确认历史，
  而不是从零开始。这在普通的 `mind_fact add` 里自动发生。
- **怀疑窗口。** 根基深的事实必须不断重新证明自己。每次事实查询都会
  衡量当前上下文和事实写入时的上下文之间漂移了多远；连续五次漂移的
  检索之后，这个事实就不再排在仍然站得住的事实前面，任何一次在上下文
  内的检索都会把计数清零。没有任何东西被隐藏或删除。漂移是在减去语料
  库均值之后的向量上测量的，因为在各向异性的嵌入空间里原始余弦相似度
  无法区分主题（见下面的 `mgimind calibrate`）。当前上下文是正在运行
  的进程自己最近的查询，所以这只在一个保持常驻的 `mgimind mcp` 或
  `serve-http` 会话内部生效；一次性的 CLI 命令还没有上下文，所以不会
  因此惩罚任何事实。这个功能以 shadow 模式上线：漂移会被测量和记录，
  但不会改变任何事实，直到你根据自己存储的数字设置
  `doubt_drift_threshold` 并把 `doubt_drift_mode` 切到 `"enforce"`。
  一个后台任务会单独重新测试已经安静下来的根基深事实，并遵守硬性
  保证：绝不在工具调用期间运行、每轮有上限、按负载调整节奏。
- **继承折扣。** `mind_context` 的简报（会话开始时看到的内容）会把它
  展示的每个事实在这个进程里标记为继承得来的。如果一个决斗中的挑战者
  只是重新提出了这些继承事实中的一个（代理只是在复述别人告诉它的东西，
  而不是独立地在现场重新确认），那么这次挑战只按一半权重计算。一旦
  代理真的在现场重新断言了这个事实并且顺利落地（没有冲突），这个标记
  就会被清除。单一来源衰减（同一来源重复确认的权重逐次递减）已经有
  公式（`diversity_weighted_count`），但目前还没有实时调用者，没有
  实现，今天也没有"不能自我确认"这样的保证。
- **事实上的两条时间轴。** 记录时间（`created_at`/`valid_until`：存储
  什么时候得知/废止一个值）和被取代的历史链条一起构成双时态：一个
  predicate 可以通过 `mind_predicate` 注册为单值、temporal-single
  （只有一个当前值，但之前的值会保留，可以通过 `mind_history` 按日期
  查询）或多值，被取代的值会从默认排序中隐藏，而不是被抹除。一条可选
  的第二轴，世界时间（`valid_from`，写入时可设置），记录的是这个事实
  在现实世界中从什么时候开始成立，而不是存储什么时候听说它。
  `mind_fact action=query` 配合 `as_of` 和 `world_time=true` 会按这
  条轴解析时间点查询，对于没有 `valid_from` 的事实则回退到记录时间。
  已有的事实不需要任何迁移：它们只是没有 `valid_from`，行为和以前
  完全一样。
- **显式 invalidate 是最终的。** `mind_fact action=invalidate` 是一道
  单向门：之后重新写入同一个三元组会被拒绝（verdict 为
  `invalidated`），而不是悄悄把它复活。`mind_fact action=restore` 是
  唯一的恢复方式。
- **类型化的结果信号。** `mind_outcome` 记录一个记住的修复方法是否真的
  起作用了（`test_passed`、`code_compiled`、`user_confirmed`、
  `cited_by`）。真实的成功会提高一条记忆的权重并把一个 procedure 标记
  为 verified；失败会把权重往下拉，而不是被忽略。

这些是研究形态的机制，它们的调参常量还在校准中（`duel.rs` / `doubt.rs`
里的 `TODO(phase-4-calibration)` 标记是诚实的）。重点在于这个"形状"：
一套会和自己争论、会降级不再站得住的东西的记忆，而不是无限堆积。

`mgimind calibrate` 衡量这个形状是否按预期表现。它把一组真实的冲突场景
跑过实际使用的决斗公式，报告有多少落在了一个人会预期的结果上：一个
没有支撑的新说法不能压倒一个根基深的信念，一个 CI 信号可以，单纯的
重复是共存而不是覆盖。目前 15 个场景里有 14 个符合预期；不符合的那一
个会连同原因一起打印出来，而不是被隐藏，这套测试在 CI 里运行。它同时
报告怀疑窗口的漂移分布，这份报告的存在本身就是因为它发现了问题。漂移
阈值是 0.4，是在 384 维的 MiniLM 空间里定的，换成默认的 768 维
multilingual-e5 之后也没有改。在一个真实存储上测量，400 条记忆、全部
79800 对，原始余弦相似度的范围是 0.666 到 0.972：这个阈值一次都触发
不了。语料库均值向量的范数是 0.884，所以这个余弦相似度几乎全是每个
嵌入都共有的一个分量。中心化修正了这个测量问题，`calibrate` 会根据你
自己存储产生的漂移给出一个阈值建议，而不是用一个在不同嵌入空间之间
搬运过来的常量。

这衡量的是有效性模型的 *形状*，和检索召回率（R@k，见
[BENCHMARKS.md](BENCHMARKS.md)）是分开的。这是两个不同的数字，永远
不该出现在同一张表里。

## 为什么用它

没有记忆的助手每次会话都需要重新给上下文，无法在昨天的工作之上继续。常见的
变通方式是你自己维护笔记、标签和文件夹，但助手仍然无法按语义读它们。

MGI-Mind 与 Obsidian、Notion 的根本区别：**系统决定写下什么，不是你。**
MCP 服务器实时读助手在做什么，并通过相关性门把事实、决策、修复路由进存储。
你不归档，不打标签，不决定"什么值得保存"。低信号候选会落到隔离区
（再次被重申时可恢复），而不会污染检索。

与显而易见的替代方案的对比：

- **普通笔记（Obsidian, Notion）。** 作为个人笔记本很强，但助手无法按
  语义检索，而且对一堆 `.md` 文件来说每次按键都"同等重要"。
- **裸向量数据库。** 给你语义检索，但没有精确词项匹配、没有重排、没有
  去重、没有会话、没有事实、没有秘密处理、没有相关性门、没有程序性记忆。
  这些都要你自己组装。
- **托管的"记忆"API。** 你的数据在别人的服务器上。同时关闭了对去重行为、
  相关性门实际在做什么的可检查性。

MGI-Mind 是组装好的本地版本：混合 + 重排检索、相关性门、去重、事实、会话、
程序性记忆（"错误 → 修复"剧本）、终端 vault，全部封装在你自己运行的一个
程序里。

## 快速开始

一条命令。安装器把程序放到 PATH，并运行 `init` + `doctor --fix`
（后者会拉取 Qdrant、ONNX Runtime 和模型）。也可以直接让你的编码代理
按照 [`AI_INSTRUCTIONS.md`](AI_INSTRUCTIONS.md) 安装 mgi-mind：
那里不仅讲了安装好之后怎么用，也讲了安装本身。

**Linux / macOS：**

```bash
curl -fsSL https://raw.githubusercontent.com/madgodinc/mgi-mind/main/install.sh | sh
```

**Windows**（PowerShell）：

```powershell
irm https://raw.githubusercontent.com/madgodinc/mgi-mind/main/install.ps1 | iex
```

安装完成后，会打印出把服务器接入 Claude Code 的确切命令：

```bash
claude mcp add mgimind -- /home/you/.local/bin/mgimind mcp
```

`mgimind mcp` 本身就是 MCP 服务器；它在整个会话期间运行，模型保持热加载，
首次使用时会拉起内置的 Qdrant。把 [`AI_INSTRUCTIONS.md`](AI_INSTRUCTIONS.md)
给助手看一次，让它了解协议（记录会话、回答前先检索、秘密用 vault）。

`doctor --fix` 把模型下载到 `~/mgimind/`：嵌入模型
（multilingual-e5-base，量化 ONNX，约 270 MB）以及重排器
（bge-reranker-base，量化 ONNX，约 280 MB）。ONNX Runtime 和 Qdrant 程序
放在 `mgimind` 程序自身旁边，所以 `doctor` 报告缺少库时，指的是安装目录，
不是 `~/mgimind/`。

### 通过 npm（任意 MCP 客户端）

装有 Node.js 18 或更新版本时，npm 包会为你的平台安装预编译的二进制文件，
并按发布版的 SHA-256 校验：

```bash
npx -y mgi-mind init          # 创建 ~/mgimind
npx -y mgi-mind doctor --fix  # 下载 Qdrant 和模型
claude mcp add mgimind -- npx -y mgi-mind mcp
```

其他客户端在自己的 MCP 配置里使用同一条命令：
`"command": "npx", "args": ["-y", "mgi-mind", "mcp"]`。

### 安装器选项

- `INSTALL_DIR=/opt/mgimind curl ... | sh`：装到非 `~/.local/bin` 的位置。
- `MGIMIND_TAG=v2.10.0 curl ... | sh`：锁定具体版本，而不是 `latest`。
- `SKIP_DOCTOR=1 curl ... | sh`：只放下程序；之后自己运行 `init` + `doctor --fix`。

### 手动安装（不用脚本）

如果不想把脚本管道给 shell，从 [Releases](https://github.com/madgodinc/mgi-mind/releases/latest)
下载对应平台的压缩包，把 `mgimind` 放到 PATH，然后：

```bash
mgimind init
mgimind doctor --fix
claude mcp add mgimind -- /absolute/path/to/mgimind mcp
```

从 CLI 试用（同一个程序也是普通命令行工具）：

```bash
mgimind create work
mgimind add work "部署服务器 10.0.0.5:8080，SSH 用 deploy@"
mgimind search "如何连接部署服务器"
```

### 平台说明

- **Linux x86_64、macOS arm64 和 x86_64、Windows x86_64**：
  每个版本都有预编译程序。安装器会自动选对。
- **macOS PATH**：zsh 不会把 `~/.local/bin` 加入 PATH，所以安装器会把
  `export PATH` 写进 `~/.zshrc` 并告知你。输入 `mgimind` 前请开一个新终端。
  设置 `MGIMIND_NO_PROFILE=1` 可让安装器不碰你的配置文件。
- **macOS Intel 与 ONNX Runtime**：1.24 起不再提供 `osx-x86_64` 构建，
  因此 Intel Mac 使用 ONNX Runtime 1.23.0，其余平台使用 1.24.2。
  程序请求 C API 23，两个版本都能提供。
- **macOS 首次运行检疫**：安装器会自动清除，但通过浏览器下载的程序需要
  `xattr -d com.apple.quarantine /path/to/mgimind`。发布版为 ad-hoc 签名而非
  公证；从 Sequoia 起，右键 → 打开 对命令行程序已失效，请用 `xattr`，
  或在系统设置 → 隐私与安全性中放行一次。
- **Windows**：SmartScreen 可能对未签名的 `mgimind.exe` 发出警告
  （"Windows protected your PC"），选择 **More info → Run anyway**。
  杀毒软件也可能隔离程序或它下载的模型；如果 `mgimind doctor` 报告某文件
  已下载但缺失，在 AV 中允许 `mgimind.exe` 和 `%USERPROFILE%\mgimind`
  文件夹，然后重跑 `mgimind doctor --fix`。代码签名以去掉 SmartScreen
  提示在路线图中。

### 从源码构建

需要 Rust 工具链（`rustup`）；无其他依赖。

```bash
git clone https://github.com/madgodinc/mgi-mind.git
cd mgi-mind
cargo build --release                  # 程序：target/release/mgimind
```

然后运行 `target/release/mgimind init && target/release/mgimind doctor --fix`
并用 `claude mcp add mgimind -- /absolute/path/to/target/release/mgimind mcp`
接入。

## 使用方式

**从 CLI：**

```bash
mgimind add notes "妈妈生日 3 月 14 号，她喜欢牡丹" --source personal
mgimind search "妈妈什么时候生日"
#  1. [notes] (score: 0.94) 妈妈生日 3 月 14 号，她喜欢牡丹
#     source: personal

mgimind fact add "user" "prefers" "Rust"
mgimind fact query "user"
#   user -> prefers -> Rust

mgimind history --limit 3              # 最近的三条记忆
mgimind stats                          # 各库、事实、会话的计数
```

**通过助手（MCP）。** 接入后，直接对话即可。助手会自己调用工具：

```
你：  记一下，staging 数据库密码在 vault 里，键叫 "staging-db"
助手：(mind_add) 已保存。秘密本身留在你的终端 vault 里，不在这里。

你：  staging 上用的什么数据库？
助手：(mind_search "staging 数据库") Postgres 16，主机 db-staging.internal:5432
```

检索按层级返回结果，让助手谨慎使用 token：`--tier 1` 是约 100 字符的片段，
`--tier 2`（默认）约 500 字符，`--tier 3` 是全文。

## 工作原理

```
  你的 AI 助手
        |  MCP（基于 stdio 的 JSON-RPC）
        v
  mgimind mcp（一个 Rust 进程：MCP 服务器 + 嵌入器，模型常驻）
        |  首次使用时启动
        v
  Qdrant（本地，仅 loopback）
        |
        一个 "memories" 集合，每个点两种向量：
        稠密（e5，语义）+ 稀疏（TF-IDF，精确词项）
```

**存储。** 所有记忆都在一个 Qdrant 集合里。每个点上的 `library` 字段分隔
命名空间（work、personal、某个项目），查询可以过滤到一个库，也可以跨所有
库。点的 ID 是 `library + content` 的 UUIDv5，所以同样的文本添加两次只是
覆盖同一个点，没有重复、没有竞态。`created_at` 的 datetime 索引让
`history` 直接返回最新 N 条，不必扫描全部。

**嵌入。** 文本通过 ONNX Runtime 在本地嵌入。默认是 multilingual-e5-base
（768 维），英文强，也能处理混合语言。嵌入器模型敏感：池化方式（mean
或 CLS）、`token_type_ids` 输入、query/passage 前缀都在配置里，
换模型不需要改代码。输入限制 512 个 token；`add` 会把长文本切分，
不会让超出上限的部分静默丢失。

**检索。** 查询嵌入一次。Qdrant 在一次 Query API 调用里同时跑稠密 ANN
检索和稀疏检索，并用 RRF 融合。如果开了重排，前 `rerank_top_k` 个候选
会被交叉编码器重新评分并重新排序。如果给了 `library` 过滤器，会作用于
两路。

**安全。** 下载会对照 pinned SHA-256 校验（fail-closed）。Qdrant 只绑定
到 loopback，可以要求 API key。Vault 只在终端使用，主密码与解密后的
秘密永远不会经过 MCP 通道。文件写入是原子的（临时文件、fsync、rename、
fsync 目录），所以崩溃后留下的要么是旧文件，要么是新文件，绝不会是
损坏的文件。

## 命令参考

### 记忆

| 命令 | 作用 |
|---|---|
| `mgimind add <library> <content> [--source <tag>]` | 存一条记忆。长文本会被切分；打印存了多少块。 |
| `mgimind search <query> [--library <l>] [--limit N] [--tier 1\|2\|3]` | 混合检索后重排。Tier 决定返回多少文本。 |
| `mgimind history [--limit N]` | 最新的记忆，新的在前。 |
| `mgimind delete <library> <id>` | 按 id 删一条记忆（id 在检索结果里显示）。 |
| `mgimind context` | 紧凑的会话开始简报：上次会话、近期事实、各库。 |

### 库

| 命令 | 作用 |
|---|---|
| `mgimind create <name>` | 注册一个库。 |
| `mgimind list` | 列出库。 |
| `mgimind drop <name>` | 删除一个库及其所有记忆。 |
| `mgimind stats` | 各库、事实、会话的计数，以及 vault 状态。 |

### 知识图谱

| 命令 | 作用 |
|---|---|
| `mgimind fact add <subject> <predicate> <object> [--valid-from <date>]` | 存一条事实三元组。重新写入同一个三元组会提高它的确认计数，而不是简单覆盖；对一条已被显式作废的三元组重新写入会被拒绝，不会使其复活。`--valid-from` 可选，标记这件事在现实世界中成立的时间。 |
| `mgimind fact query <term> [--as-of <date>] [--world-time] [--history]` | 查找 term 出现在 subject、predicate 或 object 中的事实；`--as-of` 按时间点查询（默认按记录时间，`--world-time` 切换为按 `valid_from`）。 |
| `mgimind fact invalidate <id>` | 软删除一条事实（保留在磁盘上，标记为无效，查询时隐藏）。 |
| `mgimind fact restore <id>` | 撤销 invalidate，唯一的恢复方式。 |

### 技能

过程记忆回答的是「刚出了错，上次是怎么修的」。技能回答的是「我正要做 X，
这里有没有既定的做法」。存储与结果信号相同，不同的是时机：按任务匹配，在
动手之前。上下文里带的是目录（名称与触发条件），助手因此知道有哪些技能，
只在真正用得上时才取出正文。

| 命令 | 作用 |
|---|---|
| `mgimind skill set <名称> --when <触发条件> --body <正文>` | 写入一个技能。名称即身份：再写一次是就地修改并保留历史。`--body-file <路径>` 从文件读取正文。 |
| `mgimind skill match <任务> [--limit N]` | 适用于该任务的技能，按相关性与实际效果排序。 |
| `mgimind skill list` / `mgimind skill show <名称>` | 目录，或某个技能的全文。 |
| `mgimind skill outcome <名称> [--failed] [--verify]` | 记录用下来如何。`--verify` 只用于确定性信号，不是凭感觉。 |
| `mgimind skill rm <名称>` | 删除技能及其结果历史。 |

### 会话

| 命令 | 作用 |
|---|---|
| `mgimind session start --agent <name>` | 开始一个助手的会话日志。 |
| `mgimind session end --agent <name> --summary <text>` | 用一段摘要结束会话。 |
| `mgimind session last [--agent <name>]` | 显示上一次会话（可选只看某个助手）。 |

### Vault（仅终端）

| 命令 | 作用 |
|---|---|
| `mgimind vault store <key> <value> [--category c] [--desc d]` | 存一个加密秘密。 |
| `mgimind vault get <key>` | 取一个秘密（会提示主密码，然后再确认一次）。 |
| `mgimind vault list` | 列出键名（永远不显示值）。 |
| `mgimind vault delete <key>` | 删一个秘密。 |

### 服务与数据

| 命令 | 作用 |
|---|---|
| `mgimind mcp` | 以 stdio 模式运行 MCP 服务器（助手连接的就是这个）。一个常驻进程；自动启动 Qdrant。 |
| `mgimind serve` / `mgimind stop` | 手动启动 / 停止内置 Qdrant（一般不用，`mcp` 会自己处理）。 |
| `mgimind migrate [--purge]` | 把老的按库分开的集合重新嵌入到统一的 `memories` 集合。幂等。`--purge` 会在之后删除老集合。 |
| `mgimind backup <file>` / `mgimind restore <file>` | 数据目录的 gzip+tar。Qdrant 可访问时，每个集合通过它自己的快照 API 采集，而不是直接拷贝可能正在被写入的 `qdrant/storage`；`models/` 始终被排除（`doctor --fix` 可重新下载）。`--encrypt` 把同样的归档包进 AES-256-GCM。 |
| `mgimind export [--format json\|md] [--output <dir>]` | 把记忆导出到文件。 |
| `mgimind import <obsidian\|markdown> <path> [--library <l>]` | 导入一个 markdown 文件夹（递归，会切分）。 |
| `mgimind doctor [--fix]` | 健康检查；`--fix` 会下载缺失的内容。 |

## 配置

配置在 `~/mgimind/config.json`。影响检索的字段：

| 字段 | 默认 | 含义 |
|---|---|---|
| `model_name` | `multilingual-e5-base` | `models/` 下的嵌入模型目录。 |
| `vector_size` | `768` | 嵌入维度。必须与模型一致。 |
| `pooling` | `mean` | `mean`（e5, MiniLM）或 `cls`（部分 XLM-R 模型）。 |
| `uses_token_type_ids` | `false` | BERT 家族模型为 `true`，XLM-R / e5 为 `false`。 |
| `query_prefix` / `passage_prefix` | `query: ` / `passage: ` | e5 需要这些；不需要的模型留空。 |
| `rerank_enabled` | `true` | 交叉编码器重排。见下方语言说明。 |
| `rerank_model` | `bge-reranker-base` | `models/` 下的重排器目录。 |
| `rerank_top_k` | `20` | 在返回 `limit` 之前取并重排多少候选。 |
| `qdrant_port` | `6334` | Qdrant gRPC 端口。 |
| `qdrant_http_port` | 无 | Qdrant 的 REST 端口，供 `backup`/`restore` 快照和 `doctor` 报告使用。未设置时按 `qdrant_port - 1` 推导（Qdrant 自身的默认配对）；只有服务器不遵循这个配对时才需要设置。 |
| `qdrant_api_key` | 无 | 如果设置，Qdrant 会以此启动，客户端用它认证。 |

## 语言与重排器

默认栈为英文优化，因为助手自身在英文上推理最强，模型也最强。这对英文优先
的项目是推荐的设置。

几个诚实的细节：

- 嵌入器（multilingual-e5-base）确实是多语言的。英文查询能找到中文笔记，
  反之亦然，单凭检索在跨语言上工作得很好。
- 默认重排器（bge-reranker-base）是英文调优的。它能改善英文排序，但
  **会降低中文排序质量**（其他非英语语言同理）。这是默认设置唯一偏向
  英文的地方。
- **如果你的内容主要是中文（或其他非英文语言）：** 设
  `rerank_enabled = false`。混合稠密+稀疏检索本身就能很好地排序这些
  语言；正是英文调优的重排器在拖累它们。或者换一个更强的多语言重排器。
- 重排每个查询都要做交叉编码器推理：20 个候选在纯 CPU 机器上大约
  1-2 秒。降低 `rerank_top_k` 或关掉重排可让检索更快。

## 更换嵌入模型

换模型通常会改变向量维度，所以现有记忆必须重新嵌入：

1. 先备份：`mgimind backup ~/mgi-backup.tar.gz`。
2. 在 `config.json` 里为新模型设置 `model_name`、`vector_size`、
   `pooling`、`uses_token_type_ids` 和前缀。
3. `mgimind doctor --fix` 下载它。只有自带默认模型有 pinned；自定义模型
   下载时会有 "integrity not verified" 警告，如果想严格校验，把它的
   SHA-256 写到 `integrity.rs` 里。
4. `mgimind migrate` 用新模型基于已存文本重新嵌入。

## 故障排查

- **"Model not found ... run doctor --fix"**：`~/mgimind/models/`
  里没有那个模型。运行 `mgimind doctor --fix`。
- **"invalid expand shape" / 推理错误**：通常是输入远超 512 tokens。
  `add` 会自动切分；如果直接调库，请先切分。
- **检索慢**：是 CPU 上的重排器。降低 `rerank_top_k`，或设
  `rerank_enabled = false`。模型在 `mgimind mcp` 进程的整个生命周期
  里保持热加载，所以一次会话只有第一次查询要付加载成本。
- **某个工具刚装好就报错**：运行 `mgimind doctor`（助手可以调用
  `mind_doctor`）；它会精确报告缺什么（Qdrant 没跑、某模型没下载、
  ONNX Runtime 缺失、文件被 AV 隔离），`--fix` 能下载的都会下载。
- **维度不匹配警告**：集合里的向量与 `vector_size` 不一致，通常是
  换过模型。用 `mgimind migrate` 重新嵌入。
- **中文结果感觉怪**：设 `rerank_enabled = false`（见上面的语言说明）。
- **mgimind 运行时 VPN、隧道或代理坏掉**：运行 `mgimind doctor`，看
  network footprint 一节。mgimind 的每个端口都绑定在 loopback 上，也
  不改动任何路由、DNS 或防火墙规则，因此它无法把流量从隧道里拉出来。
  请看同时启动的其他东西：Docker Desktop 和 WSL2 会自己加虚拟网卡，
  而启用严格路由的 TUN 客户端在网卡出现或消失时可能丢掉隧道。

## 安全

- 对 ONNX Runtime (linux-x64)、Qdrant、默认模型 (e5 和重排器)，下载
  会对照 pinned SHA-256 校验（fail-closed）。其他平台和自定义模型会
  警告而不是盲目信任。
- Qdrant 只绑定到 `127.0.0.1`，支持 API key。
- Vault 用 AES-256-GCM，密钥由 Argon2id 派生（参数 pinned，库升级
  不会把你锁在外面）。只在终端使用，主密码与解密后的秘密永远不会
  经过 MCP 通道。MCP 工具 `mind_vault_*` 返回的是终端使用说明，不是
  秘密值本身。
- 文件写入是原子的，目录会 fsync，崩溃后留下的要么是旧文件，要么
  是新文件，绝不是损坏的文件。

### 网络足迹

mgi-mind 打开的每一个套接字都绑定在 loopback 上：

| 组件 | 端口 | 绑定 |
|---|---|---|
| Qdrant HTTP | `qdrant_http_port`，默认按 `qdrant_port - 1` 推导 | `127.0.0.1` |
| Qdrant gRPC | `qdrant_port`，默认 6334 | `127.0.0.1` |
| `mind_visualize` | 4173 | `127.0.0.1` |
| `mgimind viewer` | 随机，启动时打印 | `127.0.0.1` |
| `mgimind serve-http` | 随机，或 `--port` | 未给 `--host` 时为 `127.0.0.1` |

绑定其他网卡的唯一方式是 `serve-http --host`（Docker 的 `-p` 映射需要
它），并且非 loopback 的 host 在没有 `--agent-token` 时会被拒绝。

mgimind 不安装驱动、不添加网卡，也不改动任何路由、DNS 或防火墙设置。
`mgimind doctor` 会打印这份清单，并实时探测每个端口，所以这句话你可以
自己验证，而不必选择相信。

## 状态与审计

当前版本：**2.10.0**（自 v1.0.0 起 semver 稳定）。基于 0.10.x 的审计
日志和临时 viewer、0.11.x 的隔离层 + best-effort retrieval 策略、
0.12.x 的 viewer 波次、0.13.x 的 session liveness、以及 0.14.x 的
procedural-memory 护城河（LongMemEval baseline + 来自 20 个公开仓库的
227 对 Д6 数据集）构建。三项 1.0 合约在 2.0 之前冻结：md reconcile 的
非对称「Qdrant 现在 → md 将成为」diff、`MGIMIND_MODEL_VARIANT={cpu|gpu|auto}`
开关、以及 31 工具的 MCP 表面。

项目经过 27 个问题的代码审计。**21 个完全修复，6 个部分修复**：
机制已上线，加固在继续。[`AUDIT_STATUS.md`](AUDIT_STATUS.md) 逐条
说明每个问题，包括坦诚的差距（比如 fact supersession 还没实现）。
[`CHANGELOG.md`](CHANGELOG.md) 是按版本的历史记录；
[`ROADMAP.md`](ROADMAP.md) 说明 v1.1–v2.0 的已承诺范围，以及在
v3.0 视野上**仍是候选方向**的事项。

## 项目结构

```
src/
  cli.rs         命令分派与输出渲染
  storage.rs     Qdrant：单集合、混合检索、history、stats、migrate、切分
  embedder.rs    ONNX 嵌入（模型敏感的池化、前缀、512 token 上限）
  reranker.rs    交叉编码器重排
  knowledge.rs   知识图谱事实
  procedure.rs   程序性记忆：learn / recall / outcome
  ingest.rs      自动提取并接入候选
  relevance.rs   v0.11 相关性门（长度、黑名单、决策标记、token 新颖度）
  consolidate.rs 合并重复、报告冷条目
  md_reconcile.rs  以 "md wins" 策略的 md 导入
  audit.rs       append-only 审计日志：记忆、事实、程序、技能的写入/
                 更新/删除以及隔离区状态变化（pinned blocks、kv、
                 vault 和会话尚未接入）
  viewer.rs      临时本地 HTTP viewer（axum，静态前端内嵌）
  session.rs     按助手的会话文件
  vault.rs       加密秘密 vault（仅终端）
  mcp.rs         stdio 上的 MCP 服务器（手写 JSON-RPC；进程内常驻模型）
  config.rs      配置
  integrity.rs   下载的 pinned SHA-256 哈希
  util.rs        原子写入、校验过的下载
tests/
  cli_integration.rs   对真实 Qdrant 的黑盒测试（CLI + MCP 往返）
```

## 许可证

Apache-2.0。见 [`LICENSE`](LICENSE)。
