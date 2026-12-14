# 企业部署：准备 Linux 容器镜像

本页准备管理端和 Gateway 镜像。数据库初始化、Secret、持久卷、TLS 和业务验收见
[企业部署验收](enterprise-deployment-acceptance.md)。镜像预检覆盖镜像内容和离线入口。
目标集群中的权限、真实启动与业务请求由部署验收确认。

## 镜像内容与运行契约

| 镜像 | 必需内容 | 入口 |
| --- | --- | --- |
| `hiroute/management` | `hiroute-daemon` 的 `hirouted`、`hiroute`、`hiroute-management-db`、同提交的 Console 静态文件 | `/usr/local/bin/hirouted`，部署参数指定 `--role management` |
| `hiroute/gateway` | `hiroute-gateway` 的 `hirouted` | 默认 `/usr/local/bin/hirouted`。既有本机部署可保留 `/usr/local/bin/hiroute-local-launch` |

两个包的产物都叫 `target/release/hirouted`。配方按 Cargo 包分别构建，每次编译后立即保存到对应角色目录，
并在打包前记录二进制 SHA-256。Cargo 使用各构建阶段工作区内的默认 `target/`。
管理端、CLI、数据库工具和 Console 来自同一提交，构建过程中使用锁文件及候选指定的 Rust 工具链。
`HIROUTE_BUILD_SOURCE_SHA` 在编译时提供。配方使用生产功能集，两个镜像均用于企业服务。

Console 是 `apps/desktop` 通过 `npm ci` 和 `npm run build` 生成的完整 `dist/`。
管理端启动时传入 `--management-console-assets /opt/hiroute/console`。
该公开目录固定为 `0755`，其普通文件固定为 `0644`，因此 UID 10001 可遍历目录并读取首页、JS 和 CSS，
包括构建产出的其他 chunk。详见 [Console 加载器](../crates/daemon/src/console/assets.rs)。

运行层使用 Debian Bookworm、glibc 和 UID/GID `10001:10001`。镜像中的 `HOME=/home/hiroute` 属该用户，
目录模式为 `0700`。管理清单将 HOME 指向持久卷的 `/state/home`，初始化与管理进程使用同一 UID。
附带的 `curl` 与 `/bin/sleep` 用于探针及停止钩子。每个候选都检查四个程序的动态库可用性。

公开目录的模式只用于 Console 静态文件。按现有部署契约处理 `/state`、WAL 与投射卷。
运行时根文件系统只读，`/tmp` 通过单独的 `emptyDir` 提供写入。采用现有清单时，Secret 和投射身份卷以
`0440` 随 Pod 的 `fsGroup: 10001` 供该组读取。已有 root 部署的卷按独立权限接管流程处理，
由存储管理员在进程已停、确认独占后迁移应用属主，并保留私有目录 `0700` 和私有文件 `0600`。
Kubernetes ServiceAccount、TokenReview 和 TLS 仍由部署配置提供。参见
[管理进程启动契约](standalone-cli.md#enterprise-management-process)。

## 从已提交的候选构建

需要 Git、Python 3.12 或更新版本、Docker Buildx 和可访问公共依赖源的网络。
建议给 Linux 构建环境至少 8 GiB 内存。目标平台选 `linux/arm64` 或 `linux/amd64`，与 kind 节点一致。
优先使用同架构 Linux 构建机。跨平台构建和预检需要 Docker 已配置该平台的模拟器。

从包含本工具和 [Dockerfile](../deploy/kubernetes/local-kind/images/Dockerfile) 的 checkout 执行。
`--revision` 指向同一仓库中包含该配方的已提交候选。脚本通过 `git archive` 提取该提交，
构建上下文只使用归档和明确提供的包装器代码。保留构建日志及基础镜像 digest。
Node 22.19.0 与 Debian 基础标签以及 apt 仓库会变化，重新构建后使用新交付记录。

```sh
export SOURCE_SHA='<候选完整 40 位 Git SHA>'
export PLATFORM=linux/arm64
export IMAGE_OUTPUT='<本次交付目录>'
umask 077
python3 scripts/enterprise_kind_images.py \
  --revision "$SOURCE_SHA" --platform "$PLATFORM" --output-dir "$IMAGE_OUTPUT"
```

如果现有 Gateway Pod 的 `command` 缺省，且已核实旧镜像用 `hiroute-local-launch` 注入实际运行参数，
在首次构建命令中加上 `--gateway-launcher "$APPROVED_GATEWAY_LAUNCHER"`。
该变量指向由部署方从受信交付物确认的原包装器文件，仅包含可共享的启动代码。
把端点、凭据和环境设置留在既有部署配置中。脚本逐字节打包该文件，核对摘要并保留入口，同时保留显式直接启动的能力。
包装器必须能在隔离容器中转交 `--help`，最终以 PID 1 执行 `/usr/local/bin/hirouted`。
复用包装器前确认其运行依赖及命令参数。缺少受信文件或离线探针失败时，暂停沿用包装器的升级并请部署方核实。

## 检查镜像，再交给集群

构建成功后，目标目录中的 `images.json` 含顶层 `management`、`gateway`。
每条记录含 `image`、`id`、`commit`、`arch` 和 `binary_sha256`。
`id` 是当前 Docker daemon 的本地内容 ID。标签包含提交、架构及该 ID 的 SHA-256 部分。
交付记录还包含入口、所有角色二进制的摘要、管理端 Console 文件摘要及适用的包装器摘要。
保存该文件供本机升级使用。目录中已有交付记录时，新一轮构建使用新的目录。

```sh
python3 scripts/enterprise_kind_images.py --preflight-only \
  --revision "$SOURCE_SHA" --platform "$PLATFORM" --output-dir "$IMAGE_OUTPUT"
```

这项预检在相同 Docker context 中按不可变 ID 重查镜像，校验标签指向、Linux 架构、OCI revision 和入口。
管理端的 `--version` 与 CLI 的 `version` 必须报告候选源码 SHA。
独立 Gateway 的源码绑定来自同一份固定归档、构建记录、OCI revision 及二进制摘要。
容器探针以 `10001:10001` 启动，使用只读根、禁用网络且不挂载生产卷。
预检读取整份 Console 的文件并核对摘要，解析首页中的脚本、样式及 modulepreload 引用，并用候选 glibc
的进程跟踪确认 Gateway 的 `--help` 来自 PID 1 的 `hirouted`。
使用包装器时同时检查保留的入口和直接入口。实际 Pod 的运行参数仍须由部署方核对。

已有合格镜像可复用。先确认构建记录中的完整提交、平台、两个镜像的 ID 或 registry digest、四个程序和
Console 的哈希，并核对受信的候选预检记录。如果保留了本工具生成的 `images.json`，用上述命令复核。
内部 registry 使用已核对的 digest 执行 `docker pull --platform "$PLATFORM"`，离线归档使用
`docker load -i <已核验归档>`。加载后核对本地 ID 和记录中的标签。

在与构建相同的 Docker context 中，从 `images.json` 取两个 `image` 值，供本机升级工具或 kind 加载使用。
全新 kind 环境可以执行下列命令，替换目标集群名和镜像名称。

```sh
kind load docker-image --name hiroute "$MANAGEMENT_IMAGE" "$GATEWAY_IMAGE"
```

部署清单使用对应的镜像名及 `imagePullPolicy: IfNotPresent`，隔离环境也可用 `Never`。
普通 Kubernetes 集群使用节点可访问的内部 registry 中的不可变 digest 和需要的 `imagePullSecrets`。
已有集群应由升级流程保持实际入口、参数、权限和卷绑定。镜像准备后，继续进行数据库、Console 登录和静态资源、
同步与两次真实 Gateway 请求验收。保留上一版镜像和可核对的交付记录，按部署流程执行回退。
