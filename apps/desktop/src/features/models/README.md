# Saved models and route creation

`Models` owns the saved-model list/detail view. Its primary route action appears
immediately after model identity, before defaults, pricing and source configuration.
Trials remain in their own product flow.

In Management, **Edit model** uses the selected binding ID to identify one
declaration in the Direct connection editor. The editor checks a custom draft
when the name or capabilities change. It preserves sibling declarations and
reviews the saved IDs before submission. A catalog, observed or missing fact
that cannot be round-tripped through the user declaration API keeps the model
fields read-only. **New connection** starts a clean custom draft for a different model ID. It carries over no key, binding or route. Price changes use the separate pricing editor.

In the management Console, connection check details distinguish the latest check
in the current page from the saved configuration and Gateway health. Connection
forms, network impact, key entry and lifecycle confirmations can be opened for
review. Check details appear only after a check on the selected connection.
A missing Gateway runtime status has no badge and never enables routing.
Model capabilities and network drafts start collapsed. A missing reference
preview stays unknown. Supported
Direct recheck and edit, saved-Key allowance policies and model pricing still
use their normal operations.

`CreateModelRoute` offers same-ID models from other ready saved connections and
matching existing routes. Labels are descriptive; matching uses exact upstream IDs
and stable Binding IDs. Merely opening the dialog or editor never saves a route.

`model-route.ts` builds a shared-authoring request, retaining selected candidate
order and an existing fixed route's settings/reasoning. `PlanEditor` gets current
authoring defaults and guards the exact existing head before adding candidates.
New routes prefill the upstream ID as display name, retain the standard automatic
invocation name, and start in fixed mode with delegation off. Native budget-only models receive an editable minimum budget
in this explicit creation flow. Save uses the ordinary protected publication path.
Unsupported aliases and concurrent changes remain explicit; existing routes are
never silently converted to another strategy.

Purpose is optional for routing, and required when enabling delegation. The Domain
enforces this condition on publication and reopen; Agent and Gateway catalogs use
the route display name when its saved purpose is empty, preserving their nonempty
description contracts.

Missing capability, exact limit and reasoning facts on saved registered OpenAI/Anthropic API models are resolved by
the shared scoped metadata default in `hiroute-integrations`. The daemon uses the
same default for model/default reads and candidate materialization. It matches the
registered target, protocol, authentication, product and exact upstream ID, and
preserves explicit source values, exact FollowOfficial intent and frozen
publications. PreserveSaved protects meaningful saved facts; an absent or generic
runtime-fallback capability fact can still receive this missing-value default.
The read projection does not rewrite stored sources or qualify entitlement.

OpenAI API-scoped provider/model records can fill absent binding metadata only
when the exact API root, authentication, protocol and ID match the installed
official connector's native effort convention. Their effort sets are ordered
natively; conflicts and withdrawn bindings stay unresolved. Subscription records
never supply API controls.

Model capability editing has two visible modes: Custom and Follow HiRoute model
metadata. Custom values, including unknown, are source-default choices sealed by
the ordinary preview/save operation; they do not rewrite source membership or
credential evidence. Legacy preserved/official-locator policies retain their exact
meaning and bytes. New model/default reads and publication share the effective
projection; already published revisions keep their frozen capabilities.

The editor opts into a same-snapshot native reference so a saved Custom unknown
choice can later restore its exact native parameter without guessing from model
names. This does not change the current custom value. Each native kind keeps its
staged draft while switching kinds; compatible native companion controls are
retained during both native and connector-owned materialization.

In Management, `RouteMappings` projects published routes and marks current drafts.
`route-mapping.ts` selects active candidates for both directions and compares
the current editor with the published route. Resolve a binding to its source and
model reference before navigation. The route editor owns all writes and confirmation.
