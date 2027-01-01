# 在 Linux 上安装 HiRoute

Linux 版提供 Omarchy 桌面应用，以及适用于服务器、远程工作站和自动化环境的独立 **Web UI 与 CLI**。你可以在浏览器中接入模型、配置路由与 Agent、查看会话和管理委派任务。独立服务无需桌面环境，CLI 也支持完整管理流程。

[下载页](/zh/download/)列出已发布的安装包。完整安装包包括本机服务、Gateway、CLI、Web UI 控制台文件，以及供 Agent 使用的管理 Skill。

独立服务安装包支持 `x86_64` 和 ARM64（`aarch64`），要求 glibc 2.31 或更高版本。安装需要 `curl` 与 Python 3，按当前用户运行。

<h2 id="omarchy">Omarchy 桌面应用</h2>

在 [Omarchy 安装页](/zh/download/#omarchy) 选择对应架构的签名 Arch 包，按 [Omarchy 安装指南](/zh/docs/install-omarchy/) 验证签名并使用 `pacman` 安装。从 Apps 打开 HiRoute，首次运行时安装后台服务，或连接已有的兼容服务。桌面应用与 CLI 共用模型、路由、Agent 和会话。

<aside class="agent-guide" id="agent-cli" aria-label="给 Agent 的操作指引">
<div class="agent-guide-heading"><strong>让 Agent 参考本页执行</strong></div>

复制以下指引到 Agent 对话中，再说明你想完成的操作。内容包含文档链接、内置技能入口和 CLI 线索。

<details class="agent-guide-preview">
<summary>查看给 Agent 的内容</summary>

```text
请先阅读以下文档，结合我在对话中提出的目标，用 HiRoute CLI 完成“在 Linux 上安装 HiRoute”相关操作。目标不明确时，只询问必要信息。

本页文档：https://hiroute.ai/zh/docs/install-linux/
CLI 参考：https://hiroute.ai/zh/docs/cli/

先按文档完成本次安装或检查目标。在 Omarchy 上按下载区的步骤验证并安装签名包。安装后，引导我在“Agent → HiRoute 管理 → 启用”中开启产品内置管理技能，后续配置交给该技能：https://hiroute.ai/zh/docs/#management-skill

按目标选择下列 CLI 或控制台操作。运行 CLI 命令时请加上 hiroute 前缀。
- 启动与检查服务：service start · service status · system status
- 配置并打开浏览器管理：console init · console open
- 在企业控制台通过“网关配置 → 工作区内容采集”修改受管采集策略；同页的“上游原始正文采集”是独立且默认关闭的开关。分别设置请求和响应正文上限后选择“保存正文上限”。可在“会话”中选中请求后打开“运行记录 → 上游原始正文”，查看上游尝试或原样下载保留字节；同时确认控制台显示的已保存策略及同步状态。
- 在企业 Web UI 浏览模型目录：首页 → 新模型 · 模型 → 浏览全部模型资料
- 发现配置目标与下一步：quickstart · schema list
- 开启管理技能、配置模型和路由：agents connect preview --management enable → agents connect apply · compute · routing

界面与 CLI 连接同一个 HiRoute 服务，共用配置和执行记录。先读取现状并复用已有配置；参数以本机命令 --help 和 hiroute schema show --command-id COMMAND_ID --include-schema 为准。按内置技能完成所需预览、应用与核验，最后说明结果。
```

</details>
</aside>

## 1. 安装独立服务

运行以下命令安装最新稳定版：

```sh
curl -fsSL https://hiroute.ai/install.sh | sh
```

希望先检查脚本时：

```sh
curl -fsSLo install.sh https://hiroute.ai/install.sh && less install.sh
```

查看并确认刚下载的脚本后，再运行它。

```sh
sh install.sh
```

入口安装到 `~/.local/bin`。如果终端找不到 `hiroute`，把下面一行加入 shell 配置并重新打开终端：

```sh
export PATH="$HOME/.local/bin:$PATH"
```

安装脚本会下载最新稳定的独立服务版，并在安装前检查架构与文件完整性。

升级时使用同一个安装脚本。替换程序之前，安装器会检查存储升级前提。若需要能够还原旧版，请保留配套安装包和完整数据备份。启动新版服务后，打开已保存的路由并发送一个小请求。启动失败和整组恢复的操作见 [Linux CLI 与服务参考](https://github.com/higress-group/HiRoute/blob/main/docs/standalone-cli.md#storage-upgrade-recovery)。

## 打开 Web UI

Web UI 通过 HiRoute 的认证 Web 控制台提供，Linux 默认关闭。可以在安装时选择本机访问和端口：

```sh
curl -fsSL https://hiroute.ai/install.sh | sh -s -- --console-mode loopback --console-port 5838
```

也可以安装后、启动服务前配置：

```sh
hiroute console init --mode loopback --port 5838
```

需要其他电脑访问时，使用 `--mode network --listen 192.0.2.10 --port 5838 --allow-plaintext-network`，把示例 IP 换成主机可达地址。监听 `0.0.0.0` 等通配地址时，还需 `--advertise-address IP` 指定链接中的实际地址。安装器对应参数以 `--console-` 开头，明文风险确认仍为 `--allow-plaintext-network`。升级时不传这些选项会保留已有配置。

服务启动后，`hiroute console open` 为实际已监听的本地或远程地址生成两分钟有效、仅可使用一次的登录 URL。把链接放到自己的电脑上打开即可，服务器不需要桌面；这个命令不会启动监听。修改配置需要重启服务后生效。远程 HTTP 页面持续提示明文传输风险，也可使用 CLI 创建的具名 token 重复登录。详见 [控制台指南](https://github.com/higress-group/HiRoute/blob/main/docs/web-console.md)。

企业构建可用前台管理角色连接 PostgreSQL 工作区。通过反代登录时，在管理进程环境的 `HIROUTE_MANAGEMENT_CONSOLE_ORIGINS` 中配置精确 origin，再用控制台具名 token 登录。[企业管理进程启动说明](https://github.com/higress-group/HiRoute/blob/main/docs/standalone-cli.zh-CN.md#企业管理进程)

在管理控制台打开**网关集群**并选择**刷新**，对比各网关的目标版本与已确认版本，查看拒绝原因和最近联系时间。展开**历史记录**可查看超过 60 秒未成功同步的实例。最近联系的实例若拒绝了配置，折叠历史记录后仍会显示拒绝原因。请在 Kubernetes 中确认 Pod 就绪状态。

在已部署受管采集的环境中，管理员可通过**网关配置 → 工作区内容采集**开启或关闭请求与响应正文采集。工作区策略默认关闭，保存时无需注册 Gateway 或重启服务。Gateway 同步后应用策略，控制台显示已保存状态，尚未确认各 Gateway 是否已应用。静态部署下切换不可用。[工作区内容采集](https://github.com/higress-group/HiRoute/blob/main/docs/web-console.md#workspace-content-capture)

如需保留原始上游正文，使用**网关配置 → 上游原始正文采集 → 开启采集**。此开关独立于会话内容采集且默认关闭，开启后持续记录每次上游尝试，包括回退与 SSE。进入**会话 → 选择请求 → 运行记录 → 上游原始正文**，分别展开请求或响应。请求和响应各自显示保留字节数、已观察字节数，以及完整、未完成或截断状态。可查看格式化 JSON 或逐条查看 SSE 事件，也可切换到**原始文本**查看原始分帧。二进制或非 UTF-8 正文提供十六进制预览。点击**下载保留字节**可原样保存仍可用的字节，包括二进制数据和截断后保留的部分。缺少正文可能是未采集、待送达、已过期或已删除。关闭后已有正文仍受保留和会话删除规则管理。正文可能包含敏感内容。[上游原始正文采集](https://github.com/higress-group/HiRoute/blob/main/docs/web-console.md#upstream-raw-body-capture)

在**上游原始正文采集**中分别填写请求与响应正文上限，再选择**保存正文上限**。每个方向可设为 256 至 1024 KiB 的整数，默认 256 KiB。Gateway 同步后的新请求使用新限额。较大的文本正文预览前 256 KiB，下载包含全部已保留字节。上游正文独立过期，默认保留 7 天。队列已满或长时间无法上报时，个别尝试可能缺少原始记录。

企业管理控制台首页的**新模型**展示管理服务目录中已有的公告。通过**工作区模型 → 查看模型**进入模型页，再选择**浏览全部模型资料**，按类别筛选或搜索模型、供应商、接入产品、价格和证据来源。工作区尚未添加接入时也可以浏览。

有写权限时，可通过**添加模型**新建 API 接入，新接入使用集群网络直连。要维护已有 Native API 接入，在**模型**中选择原接入后重新检查；保存时按检查时的修订提交。如果其他管理员已修改接入，请重新读取后再检查。接入详情会显示能够确认的已保存网络策略。请在 Gateway 部署端确认实时运行状态。在 **Agent** 页查看配置和任务；发现、恢复和任务结果面板会标明需要从工作站读取的数据。请在对应工作站执行本机配置操作。

## 2. 启动服务

安装不会自动启动服务或重放请求。安装完成后运行：

```sh
hiroute service start --output json
hiroute system status --output json
```

`service start` 通过 systemd 的用户服务管理器启动后台服务，需要主机已建立相应的用户会话。精简容器或部分 SSH 环境可能没有用户服务管理器；此时可在终端以前台方式运行：

```sh
hiroute service run
```

保持这个进程运行，再从另一个终端执行 `hiroute system status --output json`。如果需要登出后长期运行，请按所在发行版的安全策略启用 systemd 用户会话或 linger；这属于主机管理设置，安装器不会替你修改。

`system status` 应显示本机服务和 Gateway 已就绪。若服务不可用，先查看：

```sh
hiroute service status --output json
hiroute service doctor --output json
hiroute service logs --output json
```

完成配置或升级后，通过接入的 Agent 发起一个小请求，验证已保存的路由。参见[快速开始](/zh/docs/)中的“发起一次真实请求”。

服务启停等本机管理命令通过 `--help` 查看。例如，下面两条命令分别列出顶层命令和 `service` 的子命令：

```sh
hiroute --help
hiroute service --help
```

## 3. 发现业务命令

模型、路由、Agent、会话和委派任务的命令还提供 schema，用来说明当前版本接受的请求字段和返回结果。写自动化脚本前，先查看对应命令的 schema 和帮助：

```sh
hiroute schema list --output json
hiroute schema show --command-id compute.connection.test --output json
hiroute compute connection test --help
```

可以先复制下面这组只读命令熟悉当前机器，不需要先准备配置 JSON：

```sh
hiroute compute scan --output json
hiroute compute list --output json
hiroute routing list --output json
hiroute agents scan --output json
hiroute agents list --output json
hiroute sessions status --output json
```

它们分别展示可发现的来源、已有路由、可接入 Agent 和观测状态。需要修改配置时，使用查询结果中的实际 ID，再查看对应 `options`、`schema show` 和具体子命令的 `--help` 来准备请求。

保存配置通常分两步：先用 `preview` 查看将发生的变更，再用 `apply` 提交同一份变更，并带上预览返回的摘要和版本号。连接提供 `test` 时，可先检查连接。决策连接的预览与保存都使用 `decision services apply`，具体格式见 [CLI 指南](/zh/docs/cli/)。密码或 API Key 通过 `protected-input` 传入，不放进普通 JSON、命令参数或日志。

## 4. 配置模型、路由与 Agent

在独立服务 role-all 的 Web UI 中，推荐按[快速开始](/zh/docs/#management-skill)在“Agent → HiRoute 管理”中开启内置管理技能，让 Agent 帮你配置模型和路由。即使浏览器在另一台电脑上，页面中的路径、Agent 安装和原生文件也都属于服务所在主机。应用更新、登录自启等桌面宿主功能不会显示在浏览器中。

使用终端或自动化时，可以按下面顺序通过 CLI 建立第一条路由：

1. 用 `compute scan/list/show` 查看可用来源；自定义 API 使用 `compute connection options/test/preview/apply`，需要浏览器授权的来源再使用 `authorize`。
2. 用 `models show` 核对候选模型能力。
3. 用 `routing options` 取得当前选项和版本号，再用 `routing preview/apply` 创建并发布路由；用 `routing list/show` 检查结果。
4. 用 `agents scan/list/check` 发现本机 Agent，再用 `agents connect preview/apply/status` 接入。恢复时使用 `agents restore preview/apply`，HiRoute 只撤销仍由自己拥有的配置字段。
5. 从 Agent 发起真实请求后，用 `sessions list/show/receipt/status` 查看实际路由、模型和用量，用 `value show` 查看已有价格证据下的价值记录。

Web UI、CLI 与桌面应用使用同一份服务端配置和执行记录，都需要发布路由后才生效，也遵循相同的配置恢复规则。

## 5. 任务委派

在 Web UI 的“Agent → 选择主 Agent → 任务路由 → 启用”中开启产品内置委派技能，选择委派时机并完成技能检查。然后直接向主 Agent 说明任务目标和工作目录，由技能发现可用路由、执行任务并取回结果。

界面中的“任务记录”与 CLI 的 `worker list`、`worker status`、`worker result` 读取相同记录。完整图示与命令对照见 [Agent 智能路由](/zh/docs/task-routing/)。

## 模型信息更新

独立运行的 role-all 服务会自动从 `hiroute.ai` 获取并校验模型信息。
桌面端与 role-all Web UI 共用这个设置。
自动获取请求不携带账号、安装或用量标识，
获取信息不会调用模型或测试连接。首次发布前，服务继续使用内置模型目录。

查看当前副本或手动刷新：

```sh
hiroute models feed status --output json
hiroute models feed refresh --output json
```

关闭自动获取：

```sh
hiroute models feed settings apply --retrieval off
```

关闭后会保留服务已验证的副本。可在“模型 → 模型 Feed → 移除副本”的预览中移除副本，
并同时关闭自动获取。移除后，已发布计划仍使用发布时冻结的模型执行；新选择和默认价格
以当前仍可用的模型信息为准。

## 6. 卸载

先停止服务，再运行同一份官方安装器的卸载入口：

```sh
hiroute service stop --output json
curl -fsSL https://hiroute.ai/install/standalone.py | python3 - uninstall
```

卸载会按安装记录删除对应的程序版本目录、命令入口、服务配置和管理 Skill，保留运行数据。如果命令入口、服务配置或 Skill 已被其他程序替换，安装器会停止删除，避免误删。版本目录会整体移除，请将自己的文件保存在其他位置。

下一步阅读 [HiRoute CLI](/zh/docs/cli/) 了解输出、幂等恢复和命令边界，或阅读 [智能模型路由](/zh/docs/model-routing/) 与 [智能任务路由](/zh/docs/task-routing/) 了解产品机制。
