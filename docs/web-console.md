# HiRoute Web console

The console is served by `hirouted` in the role-all and enterprise management roles. It uses the shared
product session and the same Application transactions as Desktop. The Gateway,
Local Control and ordinary CLI remain available independently of console assets,
listener or authentication failures. Browser pages do not connect directly to Local
Control. The external Local Control Released-command gate remains unchanged.

## Configure during installation or initialization

A fresh unattended Linux installation keeps the console off. Choose its scope and
port explicitly when installing a complete package containing `console/`:

```sh
curl -fsSL https://hiroute.ai/install.sh | sh -s -- --console-mode loopback --console-port 5838
```

After installation, the equivalent initialization is:

```sh
hiroute console init --mode loopback --port 5838
hiroute service start --output json
hiroute console open
```

Open the printed single-use URL on the service host. `console open --browser` also
asks that host's default browser to open it. Initialization only saves settings;
service startup establishes the listener. `open` never starts a daemon or listener.
If it is off or failed to bind, inspect `console status`, configure it and restart
the service. Changes saved while running take effect at the next service start;
`open` continues returning the actual live address until then.

Omit `--port` for automatic selection: prefer 5838, then another free port. An
occupied explicit port fails without falling back. `console enable` also saves a
configuration, and `console disable` saves off for the next start. Upgrading with
no console installation options preserves existing settings byte for byte.

## Access from another device

Configure the service host's network IP and port before starting it:

```sh
hiroute console init --mode network --listen 192.0.2.10 --port 5838 --allow-plaintext-network
hiroute service restart --output json
hiroute console open
```

Replace the documentation address with the service host's actual reachable IP.
The printed URL now targets that **live network listener**. Open it on your own
computer; no desktop or browser is needed on the server. Its launch code expires
after two minutes and can be exchanged once, only at that origin and actual port.
The page removes the code from the URL before exchange. A local-only launch code
cannot be redeemed remotely. Do not share or log either kind of link.

For a wildcard bind, also configure the concrete IP to advertise in the URL:

```sh
hiroute console init --mode network --listen 0.0.0.0 --advertise-address 192.0.2.10 --port 5838 --allow-plaintext-network
```

The install-time equivalents are `--console-mode`, `--console-listen`,
`--console-advertise-address`, `--console-port` and `--allow-plaintext-network`.
They persist settings without starting the service. The advertised address must
have the bind address's IP family. DNS names and wildcard login URLs are not used.
Network reachability still depends on the host's routing and firewall.

An owner on the service host can run `hiroute console open --loopback-only` to use
its already-bound local recovery endpoint while network mode remains configured.
This selects a local one-use URL and preserves the separate local sign-in budget;
it does not create a listener or change the network configuration.

For repeated logins, an owner can alternatively create a named access token:

```sh
hiroute console token create --name workstation --expires 7 --output json
hiroute console token list --output json
hiroute console token revoke TOKEN_ID --output json
```

Open the console's network URL without a code and enter the token. There is no
username/password login. Token secrets are shown only at creation; the service
stores hashes. Revoking a token ends its derived sessions immediately. A daemon
restart ends every browser session and outstanding launch code. Collaboration or
Skill-authorized callers cannot mint launch codes or tokens.

Remote HTTP is unencrypted. The page warns before token entry, keeps a visible
plaintext banner after login (including login by link), and warns on secret-entry
forms while allowing authorized entry. Continue only on a trusted network; the
product does not require TLS or a password unlock.

An SSH tunnel is an alternative. Initialize loopback mode and forward the same
port printed by `console open` (5838 below):

```sh
ssh -N -L 5838:127.0.0.1:5838 user@service-host
```

Use the fresh local launch URL through that tunnel. Its browser Host and port
must match; if the local port is busy, configure a different server port and use
the same port for forwarding before obtaining a fresh link.

For the enterprise management role, configure exact reverse-proxy origins in the
daemon environment and sign in at the proxy URL with a named token. Home shows
announcements under **New models** when the management catalog includes them.
Select **Workspace models → View models** to open Models. Choose **Browse all
model information** to search the management service's catalog, filter by category,
and inspect capabilities, prices and sources, even before adding a connection.

Use **Add models** to connect a workspace API when the management service allows
writes. The sidebar reports management service availability. Check Gateway health
on the Gateway deployment. The **Agent** page shows configuration and task views.
The enterprise console shows workstation discovery, configuration recovery and
task details in their usual panels. Open a panel to see which data it can read.
Apply local Agent changes on the workstation that owns the configuration. See
[enterprise management startup](standalone-cli.md#enterprise-management-process).

## Model mappings in Management

Open **Models → Model mappings** for published routes, including disabled ones.
Each row shows the client-facing name and upstream IDs in candidate order.
Select an upstream to inspect the exact model on its connection. Under **Used in
these routes**, select a name to return to its route.

**Edit mapping** opens Routing configuration with any draft based on the current
revision. Older drafts remain separate in Smart routing. Read-only sessions offer
**View mapping**. **Publication preview** compares the edits with the published
route and identifies the client-facing name affected. It cannot enumerate client
grants or workstation Agents. Review the settings and use the existing publication
confirmation. A draft alone does not change gateway traffic.

## Online model tests in Management

Open **Models**, select a saved direct API model and choose **Upstream test**.
Check the connection, upstream model name and protocol before sending. Opening
the dialog makes no inference request. **Send test** can incur provider charges.
Avoid sensitive input. **Stop waiting** closes the dialog and discards late
results. The provider may still process and bill a request already sent.

Direct tests use the selected saved binding and the first enabled key when
authentication is required. Direct tests cannot reserve a key budget. To check
client access, select **Models → Model mappings → Gateway test** for an enabled
route. The test uses the published alias even if a draft exists. Choose the
protocol and enter a client key authorized for this route. The key is cleared
when the dialog closes. Gateway usage and content capture policies apply.

Both paths keep the form open during a test. The result area below the form
shows progress, the latest reply or an error. Scroll a long reply inside that
area. Edit the message and resend without reopening the dialog.

Read the assistant text, reported model
and token counts when available. **Elapsed** includes network and service time.
The response model can be an alias and does not prove which internal candidate
was used. Tests do not publish changes.

## Online model test endpoint

Management owners can post to `/api/console/v1/workspace/model-test` using the
existing Console bearer and tab context. The request always includes a nonempty
`message`. For `kind: upstream`, supply `source_id`, `expected_source_revision`,
`binding_id` and `expected_model_revision`. Management verifies the saved Direct
endpoint and uses its first enabled credential when required. Keys that require
budget reservations cannot be used for direct tests.

For `kind: gateway`, supply `agent_plan_id`, `head_revision`, `model_alias`,
`protocol` and a separate `client_key`. The route must be enabled at the specified
revision. Operators configure per-workspace Gateway service origins in
`sync.json` (`test_gateway_origins`) or via `HIROUTE_MANAGEMENT_TEST_GATEWAY_ORIGINS`
(JSON map `{workspace_id: origin}`), with `HIROUTE_MANAGEMENT_TEST_GATEWAY_ORIGIN`
retained as the fallback for the startup default workspace. Without a matching
origin for the target workspace, Gateway testing is unavailable. Use TLS outside
trusted private networks. The browser cannot set an endpoint. Gateway
authorization, billing and capture policies apply.

Both paths send one non-streaming text request using `responses`, `messages` or
`chat_completions`. The request uses the existing probe output ceiling of 4096
tokens. Management waits up to 85 seconds and accepts up to 2 MiB. It returns
assistant text and any reported model and token counts, or a short error code.
Closing the browser dialog stops waiting and cannot guarantee cancellation
or prevent charges. The owner audit event contains no message or key.

## Saved Native API connections

In **Smart routing**, select a published route and edit **Client-facing model name (model)** under **Routing configuration**. Confirm **Publish changes** to change the name clients send in `model`. The route ID stays the same. The old name stops accepting new calls when the publication takes effect and cannot be reused. Existing grants follow the new name. Saving a draft has no effect on traffic.

Open **Models**, select a model and choose **Edit model**. On a
custom Direct API connection with user-declared models and capabilities, edit
**Model display name** or expand **Capabilities and limits**. The display name
only identifies the model in HiRoute. **Upstream model name (model)** is the
read-only ID the gateway sends to the provider. For a different ID, choose **New connection** and enter fresh connection details. Existing routes stay on the original binding.
Choose **Check and continue**, review the models, then **Save model**. A route
or decision reference may prevent changes to capabilities or endpoints. The
endpoint and API key apply to every model on the connection. Where pricing is
available, **Edit pricing** opens a separate editor with its own save.

In the enterprise **Models** page, select the saved Direct API connection to check it again. To update a user-configured endpoint or replace its API key, open the connection editor for that source. Registered providers use their catalog endpoints. A check uses the credential for the selected source and destination. Supply a new credential when changing its destination. Enter secret material only in the credential field.

The save uses the source revision captured for the check. If another administrator edits the source, reopen its current configuration and check again. If a check fails, the saved configuration remains in effect. For a provider with a bundled model list, a configuration check alone cannot confirm a successful inference call.

## Gateway cluster

In a trusted enterprise Management Console session, the outer sidebar focuses on
**Cluster management** (default landing view, listing active workspaces as
shortcuts) and **Settings**. Local `--role all` sessions retain the standard
single-workspace sidebar unchanged.

Open **Cluster management** to inspect every registered Workspace (each
representing one isolated business gateway), its bound Kubernetes
ServiceAccounts, active Gateway instance status and PostgreSQL pool health.
Administrators can create a new blank Workspace, rename display names, bind or
unbind Kubernetes `(namespace, service_account)` pairs, and archive retired
non-default Workspaces (two-state lifecycle: `active` / `archived`).

Select any Workspace to enter its secondary navigation (**Instances**,
**Models**, **Smart routing**, **Sessions**, **Capture config**). Inside
a Workspace, **Instances** compares the target version with each Gateway's last
confirmed version, shows rejection reasons and reveals stale/replaced Pod
sessions under **History**. Archived Workspaces stay accessible in read-only
mode for historical Sessions and configuration review while rejecting writes.
The overview counts contacts in the last 60 seconds. A replaced Pod may still
appear briefly. Check Kubernetes readiness before opening traffic. Expand a
workspace to inspect its sync records. The return arrow remains available in
compact navigation.

Open **Models** in the selected workspace to configure upstream connections and
their endpoints. **Models → Model mappings** offers a Gateway test only when the
selected workspace has a configured test origin. An upstream test is independent
of that origin. Switching workspaces clears prior editor targets and cancels
outstanding workspace reads. Signing out ends local access and stops polling
immediately, even when revoking the server session takes longer.

Each browser tab isolates `ProductSession` and confirmation authority by
`(session_id, context_id, workspace_id)`.

Owner-authenticated cluster management endpoints under `/api/console/v1/cluster/`:

- `POST /api/console/v1/cluster/workspaces/read` (`{}`) returns
  `defaultWorkspaceId`, PostgreSQL `pool` metrics, and all `workspaces` with
  their active workload bindings, latest target version, gateway instances and
  whether a Gateway test origin is configured.
- `POST /api/console/v1/cluster/workspaces/create` creates a new blank `active`
  workspace and its optional Kubernetes ServiceAccount binding in one transaction.
  A binding conflict leaves the workspace ID available for another attempt.
  Control and observation initialization follows the commit and can be retried.
- `POST /api/console/v1/cluster/workspaces/update` renames a Workspace's display
  name.
- `POST /api/console/v1/cluster/workspaces/archive` archives a non-default
  Workspace, revoking its workload bindings immediately.
- `POST /api/console/v1/cluster/workloads/bind` and
  `/api/console/v1/cluster/workloads/unbind` manage `(namespace, service_account)`
  bindings. Drain traffic before confirming **Unbind**. The Console sends the
  observed `workspace_id` and `binding_generation`. If the account has been
  reassigned or rebound, HTTP 409 `WORKLOAD_BINDING_CHANGED` leaves the
  replacement intact. Review the refreshed binding before retrying.

Existing `/api/console/v1/workspace/*` and `/api/console/v1/command/*` endpoints
accept an optional `X-HiRoute-Workspace` header in Management mode (defaulting
to the startup workspace when omitted; rejected in `--role all`). The legacy
single-workspace `POST /api/console/v1/workspace/gateway-instances/read` (`{}`)
and `POST /api/console/v1/workspace/gateway-instances/pool` (`{}`) endpoints
remain supported for compatibility and pool diagnostics.

## Workspace content capture

In an enterprise management Console, open **Cluster management → workspace → Capture config → Workspace content capture**. An administrator signed in with a management
Console owner credential can turn capture on or off for the workspace. New
workspaces start with the saved policy Off. The setting covers request and
response bodies on managed Gateways. Turning it off keeps already retained
content, which remains subject to existing deletion and retention controls.

The control requires a running management SyncConfig listener with
`tier2.managed_capture: true` and a managed Tier 2 receiver bound to authenticated Pod/process identity.
Gateways need managed capture provisioning to apply the policy. Static deployments
show dynamic switching as unavailable. After bootstrap,
a click saves the workspace policy in PostgreSQL without restarting services or
registering Gateways. Gateways pick up revisions during SyncConfig and use the
policy for new requests. The Console reports the saved value and has no
per-Gateway application acknowledgement. If another administrator changes the
policy, refresh before trying again.

### Console HTTP interface

Both endpoints are JSON POSTs under `/api/console/v1/workspace/content-capture/` and
require the existing admitted origin, Console bearer and `X-HiRoute-Context`.
The workspace is bound to the management process and credentials are issued
through the existing owner-only Console flow.

- `read` takes `{}`. It returns `enabled`, `revision` and `managed_available`.
  `enabled` is the saved desired policy even when `managed_available` is false.
- `set` takes `{"expected_revision":"0","enabled":true}` and returns the same
  response fields. Revision values are decimal strings. The update is audited
  and uses PostgreSQL compare-and-set. HTTP 409 with
  `CONTENT_CAPTURE_CONFLICT` requires a fresh read. HTTP 409 with
  `CONTENT_CAPTURE_UNMANAGED` means the deployment cannot accept a policy
  change. A timeout or database failure requires a read to confirm the saved
  value.

## Upstream raw body capture

In **Gateway configuration → Upstream raw body capture**, select **Turn capture on** when original upstream bodies are needed. This separate workspace policy defaults to Off and does not enable conversation capture. While enabled it continuously captures the request body sent to each upstream and the response body received from it, including failed/fallback attempts and streamed responses. Headers and credentials are not part of the body viewer; bodies themselves may contain sensitive content. Choose separate **Request body limit (KiB)** and **Response body limit (KiB)** values and select **Save body limits**. Each direction accepts whole values from 256 to 1024 KiB and defaults to 256 KiB. Each new request takes the limits from its installed Gateway snapshot for all its attempts. Earlier captures keep their existing bytes and retention. The receiver may refuse an in-flight upload once the workspace switch is off.

In the owner Console, open **Sessions**, choose a request in the routing timeline or conversation, then open **Run record → Upstream raw bodies**. If you open Run record from the routing timeline before choosing a turn, it follows the request highlighted in the latest displayed turn. Each retained attempt shows its original ordinal and HTTP status (or that no status arrived). **More upstream attempts** loads the next page for that request.

Expand **Upstream request body** or **Upstream response body** to see retained and observed byte counts and the capture status for that direction. For bodies up to 256 KiB, valid JSON opens formatted. SSE streams show individual events, formatted JSON data where available, and a marker for a final event without a closing delimiter. Larger text bodies show a preview of the first 256 KiB. Switch to **Raw text** to inspect the original framing. Binary or non-UTF-8 bodies show a bounded hex preview. **Download retained bytes** saves the exact retained bytes for either direction, including non-UTF-8 sequences and the retained portion of truncated bodies. Downloaded files can contain sensitive content. A missing body may be uncaptured, pending, expired, or deleted.

The same managed SyncConfig/receiver prerequisites and saved-policy/application caveat apply as for workspace content capture. An unavailable receiver makes reads unavailable rather than returning a misleading empty record.

The viewer reports retained and observed lengths, truncation and end-of-stream separately. Upstream bodies remain available after conversation content expires while their own retention permits. Their deadline is measured from request start and defaults to seven days. Explicit session content deletion also erases upstream evidence. The sender uses a bounded queue separate from the Direct usage buffer. Saturation, a process restart, exhausted storage or a prolonged receiver outage can leave an attempt without a raw record. Requests continue to be served. An empty page alone does not prove that the switch was off.

When upgrading an existing managed deployment, run the migration-role `bootstrap-observation --runtime-role <runtime-role>` to install the additive policy columns. Upgrade management receivers and Console instances before saving larger limits or starting Gateways that use them. Older Gateways can sync and upload with the original 256 KiB per direction. Retain a management version that can read extended captures while these rows remain in use.

The owner-authenticated Console JSON POST endpoints are under `/api/console/v1/workspace/upstream-capture/`:

- `read` takes `{}`. `set` takes `{"expected_revision":"0","enabled":true,"request_limit_kib":512,"response_limit_kib":1024}`. An enable-only request can omit both limits and preserves saved limits. Both calls return the two limits, `enabled`, decimal-string `revision`, and `managed_available`. The owner can update the limits while capture is off. Revisions and audit actions are independent from conversation capture. Existing `CONTENT_CAPTURE_CONFLICT` and `CONTENT_CAPTURE_UNMANAGED` errors retain their meaning.
- `attempts` takes `{"request_id":"REQUEST_ID","after_attempt":null,"limit":3,"encoding":"base64"}` with a limit of 1–4. Responses contain `attempts` and `next_after_attempt`. Pass the returned ordinal as `after_attempt` for the next page. The server may shorten a page to fit a 2 MiB total retained-byte budget. Each attempt includes its ID, ordinal, expiry and paired payload. With `encoding:"base64"` each body has `bytes_base64` and a decimal-string `observed_bytes`. Omitting encoding retains the legacy `bytes` array and numeric count. Scope and read permission come from the management owner session. If visibility changes during a read, the Console discards the stale page and offers retry.

## Capture capacity and retention

In the enterprise Console, open **Gateway configuration → Capture storage and retention**. The management owner can set a capacity from 1 MiB to 1 TiB and a content retention period from 1 to 7 days. Defaults are 512 MiB and 7 days. Settings persist in PostgreSQL and take effect in the management receiver when saved.

The displayed usage counts staged Tier 2 content and retained upstream raw bodies in the workspace's current control epoch. Published conversation content has its own storage accounting. Capacity enforcement and policy updates serialize on the same usage row. Reducing capacity below current usage blocks additional capture bytes until space becomes available.

The page shows remaining space and current capacity status. Storage is full when retained bytes reach or exceed capacity. It is nearly full when some space remains and that space is at most 10% of capacity. Rejection history shows the cumulative count and the latest rejection's time and size. When that size exceeds the current total capacity, the page flags it beside the rejection history. A smaller capture can still be stored when it fits. Cleanup or a capacity increase can restore available space, and rejection history remains visible. Capacity rejection can leave raw bodies unavailable while the model request completes. A saved capture switch confirms policy configuration, and retained records confirm successful collection.

Background maintenance removes expired content in bounded batches. **Clean up expired content** runs one batch immediately and reports whether more expired content remains. Shortening retention requires confirmation because it applies to existing content. Expiry remains anchored to the original request start and the original expiry deadline. Cleanup preserves execution and accounting facts, accepts delayed usage reports and prevents expired bodies from being uploaded again. Sessions with both expired and available transcripts show incomplete content. Select an individual request to see its own status. Unexpired content remains retained until its deadline or an explicit content/session deletion.

After a shorter retention period is saved, open upstream body viewers in the same Console origin discard their displayed bodies and reload from the first page. Returning to an open viewer also checks its current read permission and expiry. You can preview, copy and download eligible bodies again after the read succeeds. Previously downloaded files stay on the device where they were saved.

The owner-authenticated JSON POST endpoints under `/api/console/v1/workspace/capture-storage/` are:

- `read` accepts `{}`.
- `set` accepts `{"expected_revision":"0","capacity_bytes":536870912,"retention_days":7}`.
- `cleanup` accepts `{"expected_revision":"0"}`.

All three return decimal-string `revision`, `capacity_bytes`, `retained_bytes`, `retention_days`, `capacity_state` (`available`, `near_capacity`, or `blocked`), `rejected_captures`, nullable `last_rejected_at_ms` and `last_rejected_bytes`, nullable `last_cleanup_at_ms`, `last_cleanup_bytes`, `cleanup_pending`, and `managed_available`. Tier 2 counts a refused sequence once and reports its decoded chunk size. Upstream raw-body rejection counts include upload retries. Workspace identity comes from the authenticated owner session. A stale revision returns `CAPTURE_STORAGE_CONFLICT`; refresh before retrying. `CAPTURE_STORAGE_UNAVAILABLE` requires recovery of the management storage connection, and `CAPTURE_STORAGE_DENIED` indicates that the current Console cannot manage this policy. After an uncertain save result, read the current policy before retrying.

Deploy the updated observation schema with the migration-role `bootstrap-observation --runtime-role <runtime-role>` before starting the updated management service. Existing counters retain their values and receive the default policy.

## Sessions and confirmations

The Sessions list reports completeness of retained conversation content separately from execution facts. **Content not captured** means the request carries evidence that capture was disabled. **Incomplete transcript** means capture has evidence of a gap. **Capture status unknown** includes older requests without enough evidence. An empty content catalog alone cannot distinguish these cases. Run records remain available according to their own retention policy.

In **Sessions**, select a request and open **Run record** to see its result. A failure reason with zero recorded attempts comes from the terminal request record. Upstream HTTP errors and confirmed interruptions after sending appear by attempt, with the recorded timeout when available. Older records can lack details. Use **Next records** if the run record has more pages. These fields are available independently of body capture.

The session bearer is stored in `sessionStorage` and sent as a Bearer header.
Cookies and persistent browser storage do not carry authentication. Each tab has
its own product context. Several clients can operate concurrently; a stale edit
shows a revision conflict, refreshes actual facts and retains the unsubmitted
draft. It does not automatically merge or replay the mutation.

Up to 16 sessions stay active. A successful new login at capacity ends the least
recently used session; closing a tab alone does not sign it out. Sessions expire
after 12 hours idle or seven days total. Failed logins are limited per address
and globally, with independent loopback and network budgets.

An authenticated console session has the same protected-operation authority as
macOS Desktop. Every protected operation still presents its page confirmation and
registers authority for the exact digest. There is no password or unlock step.
Protected uses and credential lifecycle changes are audited without credentials,
secret input or conversation bodies. Closing or expiring a context releases its
protected inputs and approvals.

Versioned product commands use the same audit and confirmation flow as other
commands. Invalid operation arguments are reported as request errors and keep a
valid console session; authentication expiry and revocation still require sign-in.

The role-all browser console exposes the shared model, routing, Agent, Worker, conversation and
settings workflows. Host-only update, CLI-entry, quit, login-start and titlebar
controls are absent. Directory actions show a path on the service host. OpenAPI
saving downloads the canonical file; clipboard failures expose manual copying.

Windows Desktop wraps the local console, checks the actual Gateway and creates
fresh one-time launch codes itself. A service restart returns it through the
bundled startup page and reconnects without credential entry. See
[Windows Desktop installation](windows-desktop-installation.md).

## Troubleshooting

- **Files unavailable:** reinstall the complete matching package. The service's
  API and Gateway do not depend on frontend assets being present.
- **Session ended:** create a fresh local launch URL or enter a valid access token.
  A browser does not silently acquire replacement owner credentials.
- **Too many failed sign-ins:** wait one minute before retrying. Network failures
  do not block a local launch link. Sign out before closing an unused console tab;
  a new login at the session limit retires the least recently used session.
- **Port/listener failure:** inspect the desired and applied console addresses;
  correct the saved listener and restart the service. Gateway settings are separate.
- **Origin denied:** use the actual console address and port. Requests with a
  foreign Host/Origin are refused; cross-origin management is not enabled.
- **A response was lost:** query the original Operation. Closing a browser or
  reconnecting does not cancel, retry or resubmit accepted work.
