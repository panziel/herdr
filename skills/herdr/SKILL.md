---
name: herdr
description: "控制运行在 herdr-core (hc) 上的 Herdr 单进程 TUI 与窗格。仅在用户明确提到 Herdr，或要求检查/控制窗格、标签页、空间、命令或其他 Agent 时使用。不要仅因任务可并行或需要后台终端而自动触发。需要 HERDR_TUI_SOCKET（或兼容模式下的 HERDR_ENV=1）。"
---

# Herdr

Herdr 是运行在 `herdr-core`（`hc`）上的单进程 TUI，负责把终端组织成空间（space）、标签页（tab）、平铺窗格与浮动窗格。终端进程由 `herdr-core` 托管，退出 TUI 后终端继续存活。

执行任何控制命令前，先确认当前进程处于 Herdr 托管窗格内：

```bash
test -n "${HERDR_TUI_SOCKET:-}" || test "${HERDR_ENV:-}" = 1
```

检查失败时，告知用户当前不在 Herdr 窗格内并停止操作。不要从外部擅自操作用户正在聚焦的 Herdr 窗口。

## 两层职责分工

- `herdr` 控制窗口布局：`herdr ls`、`herdr commands`、`herdr do <command>`（默认通过环境变量 `HERDR_TUI_SOCKET` 连接当前窗口；也可用 `--control-socket <path>` 指定）。
- `hc` 控制终端与程序交互：`hc ls`、`hc get`、`hc run`、`hc send`、`hc keys`、`hc interrupt`、`hc wait`、`hc read`、`hc put`、`hc machine ls`。

禁止执行裸 `herdr` 来探测用法，裸 `herdr` 会直接启动 TUI。查看参数以已安装二进制输出为准：

```bash
herdr --help
herdr commands
hc --help
```

## 发现当前状态

```bash
herdr ls
hc ls --json
hc machine ls --json
```

`herdr ls` 返回当前 TUI 布局的 JSON，包含每个空间的 `id`、每个标签页的 `id` 与每个窗格的字段：

- `pane_id`：窗格 ID（如 `w1:p1`）
- `terminal`：对应的 `herdr-core` 终端地址（如 `t1`，远程机器为 `box/t7`）
- `name`：用户指定的窗格名
- `cwd`：当前工作目录
- `focused`、`floating`、`pinned`：聚焦、浮窗与置顶状态

所有后续命令都从 `herdr ls` 的 `pane_id` 字段或 `herdr do` 返回的 `pane` 字段读取窗格 ID，并从 `terminal` 字段读取终端地址，不要凭侧边栏顺序或示例猜测。

## 窗口控制命令（`herdr do`）

调用语法：

```bash
herdr do <command> [--arg value ... | '{json}']
herdr do --control-socket <path> <command> [--arg value ... | '{json}']
```

参数类型约定：

- `--focus` 接受 `true` 或 `false`。
- `--index` 接受非负整数。
- `--argv` 接受 JSON 字符串数组，例如 `--argv '["sh","-c","ls"]'`。
- 其余参数（`--name`、`--id`、`--pane`、`--terminal`、`--space`、`--folder`、`--direction`、`--place`、`--target`、`--machine`）按字符串传递。

全部 18 条命令：

| 类别 | 命令 | 参数 | 说明 |
| --- | --- | --- | --- |
| 空间 | `space.new` | `name?` `folder?` `argv?` `machine?` `focus?` | 新建空间 |
| 空间 | `space.close` | `id?` | 关闭空间并结束其中终端 |
| 空间 | `space.rename` | `id?` `name` | 重命名空间 |
| 空间 | `space.select` | `id?` `index?` | 切换空间 |
| 标签页 | `tab.new` | `name?` `space?` `folder?` `argv?` `machine?` `focus?` | 新建标签页 |
| 标签页 | `tab.close` | `id?` | 关闭标签页并结束其中终端 |
| 标签页 | `tab.rename` | `id?` `name` | 重命名标签页（空字符串清除自定义名） |
| 标签页 | `tab.select` | `id?` `index?` | 切换标签页 |
| 窗格 | `pane.split` | `direction?` `pane?` `terminal?` `name?` `argv?` `folder?` `machine?` `focus?` | 默认向 `right` 分屏，可选 `down` |
| 窗格 | `pane.close` | `pane?` | 关闭窗格并结束对应 `herdr-core` 终端 |
| 窗格 | `pane.focus` | `pane?` `terminal?` | 聚焦指定窗格或终端 |
| 窗格 | `pane.zoom` | `pane?` | 切换窗格最大化 |
| 窗格 | `pane.rename` | `pane?` `name` | 重命名窗格（空字符串清除） |
| 窗格 | `pane.swap` | `pane?` `direction?` `target?` | 交换窗格位置 |
| 终端 | `terminal.open` | `place?` `argv?` `folder?` `name?` `machine?` | 在 `tab`/`right`/`down`/`float` 打开新终端 |
| 终端 | `terminal.keep` | `terminal` `place?` | 把后台存活的 `herdr-core` 终端收编为窗格 |
| 终端 | `terminal.park` | `terminal?` `pane?` | 移除窗格，但保留 `herdr-core` 终端继续运行 |
| 终端 | `terminal.peek` | `terminal` | 用浮动窗格预览存活的 `herdr-core` 终端 |

## 常用工作流

### 1. 在旁路窗格运行普通命令

宽窗格向右分屏（`right`），窄高窗格向下分屏（`down`）。后台执行默认加 `--focus false` 并显式传入 `--folder "$PWD"`：

```bash
herdr do pane.split --direction right --folder "$PWD" --focus false
```

从返回的 JSON 读取 `terminal`（如 `t4`），然后通过 `hc` 发送命令、等待输出并读取结果：

```bash
hc send t4 "just test"
hc wait t4 --output "test result" --timeout 120
hc read t4 --lines 120
```

`hc wait` 用于替代 `sleep`。对普通程序用 `--output <text>`，对 Agent 协作可用 `hc wait <t>` 或 `hc wait --children any|all`。

### 2. 启动并协调另一个 Agent

需要直接放在当前标签页旁侧时：

```bash
herdr do pane.split --direction right --folder "$PWD" --focus false --argv '["codex"]'
```

也可以先用 `hc run --bg` 在后台启动，再用浮窗预览或收编进布局：

```bash
hc run --bg --name reviewer --cwd "$PWD" codex
herdr do terminal.peek --terminal reviewer
```

派发任务、等待回合结束与读取输出：

```bash
hc send reviewer "检查当前 git diff 并只报告需要修复的问题。" --wait --timeout 120
hc read reviewer --lines 120
```

交互按键与中断使用：

```bash
hc keys reviewer esc
hc keys reviewer ctrl+c
hc interrupt reviewer
```

若 `hc send` 返回终端处于 blocked 状态，先用 `hc read` 检查确认界面并询问用户，不要盲目用 `--force` 强行输入。

### 3. 收起与找回后台终端

仅想隐藏窗格但保留程序继续运行时，使用 `terminal.park`（不要用 `pane.close`）：

```bash
herdr do terminal.park --terminal t4
```

之后可重新浮窗预览或收编回标签页/分屏：

```bash
herdr do terminal.peek --terminal t4
herdr do terminal.keep --terminal t4 --place tab
```

### 4. 多机器操作与传文件

```bash
hc machine ls --json
herdr do space.new --name prod --machine prod
herdr do pane.split --direction right --machine prod --focus false
hc put prod/t7 ./screenshot.png
```

## 安全与协作规则

- 后台工作默认传 `--focus false`，避免打断用户当前焦点。
- `pane.close`、`tab.close`、`space.close` 会结束对应的 `herdr-core` 终端；只想从画面收起时必须使用 `terminal.park`。
- 不要关闭不是自己创建的空间、标签页、窗格或终端，除非用户明确要求。
- 不要在活跃会话内运行 `hc server stop`，不要杀掉正在运行的 `herdr` 或 `herdr-core` 进程。
- 若超时或 `hc wait` 提前返回，先用 `hc get <t>` 与 `hc read <t>` 检查状态，不要盲目重发同一条 prompt。
- 仅在显式使用旧版 daemon 模式（`herdr --legacy` 或 `HERDR_LEGACY_DAEMON=1`）时，才改用旧的 `herdr pane` / `herdr agent` / `herdr workspace` 子命令。
