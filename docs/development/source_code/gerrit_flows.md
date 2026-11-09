# Gerrit Flows

Fuchsia's Gerrit code review site supports **Gerrit Flows**, an automation
feature that executes follow-up actions on a change (CL) once specified Gerrit
search conditions are satisfied.

With Gerrit Flows, you can configure conditional stages (`IF condition -> THEN
action`) on a change to automate common workflows:

1. **When `Presubmit-Verified+1` passes -> add reviewer(s):** Wait
   for a presubmit dry run (`Commit-Queue+1`) to pass before adding human
   reviewers, avoiding reviewer notifications while tests are still failing.
2. **When `is:submittable` -> set `Fuchsia-Auto-Submit+1` or
   `Commit-Queue+2`:** Automatically trigger submission to the Commit Queue (CQ)
   as soon as all submit requirements (such as `Code-Review+2`, owner approval,
   resolved comments, and `Depends-on` dependencies) are satisfied.
3. **Schedule `Commit-Queue+1` at a specific time:** Wait until a scheduled time
   window (for example, `is:open, wait until today at 20:00 in
   America/Los_Angeles`) before starting a presubmit dry run.

Note: Because Fuchsia repositories submit changes through the LUCI Commit Queue
(CQ), the direct `submit` flow action is disabled. Always use the `vote` action
to set **Fuchsia-Auto-Submit+1** or **Commit-Queue+2** when automating change
submission.

## Concepts

A Gerrit Flow consists of one or more **stages** evaluated periodically by
Gerrit:

* **Condition:** A Gerrit search query scoped to the change, such as:
  * `label:Presubmit-Verified+1`: True once LUCI CV presubmit succeeds on the
    current patchset.
  * `is:submittable`: True once all submit requirements (approvals,
    resolvable comments, and `Depends-on` dependencies) are satisfied.
  * `label:Code-Review+2`: True once the change has a `+2` code review approval.
  * `is:open, wait until <today|tomorrow|Weekday> at <HH:MM> in
    America/Los_Angeles`: Time-delayed trigger in US Pacific time.
* **Action:** The operation executed when the stage's condition evaluates to
  true:
  * `add-reviewer`: Adds a user (by email address) as a reviewer on the change.
  * `vote`: Casts a label vote on the change (for example,
    `Fuchsia-Auto-Submit+1`, `Commit-Queue+1`, or `Commit-Queue+2`).
* **State:** Each stage transitions through `PENDING`, `DONE`, `FAILED`, or
  `TERMINATED`.

Each stage executes a single action parameter (one reviewer or one label vote).
When multiple actions share the same trigger condition (such as adding two
reviewers and voting **Fuchsia-Auto-Submit+1** when **Presubmit-Verified+1**
passes), a single flow contains multiple stages with the same condition.

## Using Gerrit Flows with fx gh {#fx-gh}

The `fx gh` CLI provides built-in flags on `fx gh pr create` and `fx gh pr edit`
for common presubmit flows, as well as the `fx gh pr flow` subcommand for
creating, listing, and deleting flows.

All reviewer and vote flags accept either comma-separated values (for example,
`--add-reviewer alice@google.com,bob@google.com`) or repeated flags (for
example, `--add-reviewer alice@google.com --add-reviewer bob@google.com`).

### Typical fx gh workflows

#### 1. When Presubmit-Verified+1 passes -> add reviewer(s)

You can attach a flow that adds reviewers once `Presubmit-Verified+1` is set
when creating a new change, editing an existing change, or via `fx gh pr flow
create`:

```posix-terminal
# On 'pr create' when uploading a new change (using the --reviewer-on-presubmit shorthand):
fx gh pr create -t "[component] Fix issue" \
  --reviewer-on-presubmit alice@google.com,bob@google.com

# Equivalent on 'pr create' using --flow-when and --flow-add-reviewer:
fx gh pr create -t "[component] Fix issue" \
  --flow-when "label:Presubmit-Verified+1" \
  --flow-add-reviewer alice@google.com,bob@google.com

# On 'pr edit' for an existing change (1936169):
fx gh pr edit 1936169 \
  --add-reviewer-on-presubmit alice@google.com,bob@google.com

# Or explicitly via 'pr flow create' (which prepends the canonical change URL automatically):
fx gh pr flow create 1936169 \
  --when "label:Presubmit-Verified+1" \
  --add-reviewer alice@google.com,bob@google.com
```

#### 2. When is:submittable -> set Fuchsia-Auto-Submit+1 or Commit-Queue+2

To automatically vote `Fuchsia-Auto-Submit+1` (or `Commit-Queue+2`) as soon as a
change becomes submittable, use the `--autosubmit-on-submittable` shorthand flag
or an explicit `--when` / `--flow-when` condition:

```posix-terminal
# On 'pr create' when uploading a new change (using the --autosubmit-on-submittable shorthand):
fx gh pr create -t "[component] Fix issue" \
  --autosubmit-on-submittable

# On 'pr edit' for an existing change (1936169):
fx gh pr edit 1936169 \
  --autosubmit-on-submittable

# On 'pr flow create':
fx gh pr flow create 1936169 \
  --autosubmit-on-submittable

# Equivalent using explicit --flow-when and --flow-vote flags:
fx gh pr edit 1936169 \
  --flow-when "is:submittable" \
  --flow-vote Fuchsia-Auto-Submit+1
```

You can also combine `--reviewer-on-presubmit` (or
`--add-reviewer-on-presubmit`) with `--autosubmit-on-presubmit` or
`--autosubmit-on-submittable` to add reviewers once `Presubmit-Verified+1`
passes and automatically set `Fuchsia-Auto-Submit+1`:

```posix-terminal
# Add reviewers and set Fuchsia-Auto-Submit+1 once Presubmit-Verified+1 passes:
fx gh pr create -t "[component] Fix issue" \
  --reviewer-on-presubmit alice@google.com,bob@google.com \
  --autosubmit-on-presubmit

# Add reviewers once Presubmit-Verified+1 passes, and set Fuchsia-Auto-Submit+1 once submittable:
fx gh pr create -t "[component] Fix issue" \
  --reviewer-on-presubmit alice@google.com,bob@google.com \
  --autosubmit-on-submittable
```

#### 3. Set Commit-Queue+1 at a particular time

To schedule a `Commit-Queue+1` dry run at a specific time (defaulting to US
Pacific time `America/Los_Angeles` unless `in <timezone>` is specified), use the
`--dryrun-at` shorthand flag or an explicit `--when` / `--flow-when` condition:

```posix-terminal
# On 'pr create' when uploading a new change (using the --dryrun-at shorthand):
fx gh pr create -t "[component] Fix issue" \
  --dryrun-at "Today at 20:00"

# On 'pr edit' for an existing change (1936169):
fx gh pr edit 1936169 \
  --dryrun-at "Today at 20:00"

# On 'pr flow create':
fx gh pr flow create 1936169 \
  --dryrun-at "Today at 20:00"

# Equivalent using explicit --flow-when and --flow-vote flags:
fx gh pr edit 1936169 \
  --flow-when "is:open, wait until Today at 20:00 in America/Los_Angeles" \
  --flow-vote Commit-Queue+1
```

#### 4. List and delete flows

```posix-terminal
# List all flows and stage statuses on a change:
fx gh pr flow list 1936169

# Output flows in JSON format:
fx gh pr flow list 1936169 --json

# Delete a specific flow by UUID, or delete all flows on a change:
fx gh pr flow delete 1936169 <flow-uuid>
fx gh pr flow delete 1936169 --all
```

## Using Gerrit Flows in the Gerrit UI {#gerrit-ui}

You can create, inspect, and delete flows directly in the Gerrit web UI:

1. **Open the Flows tab:** On any change on
   [fuchsia-review.googlesource.com](https://fuchsia-review.googlesource.com),
   select the **Flows** tab (next to **Comments** and **Checks**) and click
   **Create Flow**:

   ![Opening the Flows tab and clicking Create Flow in Gerrit](gerrit_flows_tab.png)

2. **Configure conditions and actions:** In the **Create new flow** dialog,
   build stages interactively using the **Guided Builder** (the change URL
   prefix `https://fuchsia-review.googlesource.com/c/<project>/+/<change_number>`
   is prepended to your Gerrit condition automatically), or paste stage
   expressions into **Copy and Paste existing Flows**, then click
   **Create flow**.

### Typical Gerrit UI workflows

#### 1. When Presubmit-Verified+1 passes -> add reviewer(s)

In the **Guided Builder**, set **Condition: IF** to `Gerrit` with condition
`label:Presubmit-Verified+1`, and set **Action: Then** to `add-reviewer` with
the reviewer's email address in **Parameters**:

![Configuring a Gerrit Flow in the UI to add a reviewer when Presubmit-Verified+1 is set](gerrit_flows_add_reviewer_presubmit.png)

Alternatively, expand **Copy and Paste existing Flows** and paste (replacing
`1936169` with your change number):

```none {:.devsite-disable-click-to-copy}
https://fuchsia-review.googlesource.com/c/fuchsia/+/1936169 is label:Presubmit-Verified+1 -> add-reviewer alice@google.com;
https://fuchsia-review.googlesource.com/c/fuchsia/+/1936169 is label:Presubmit-Verified+1 -> add-reviewer bob@google.com
```

#### 2. When is:submittable -> set Fuchsia-Auto-Submit+1 or Commit-Queue+2

In the **Guided Builder**, set **Condition: IF** to `Gerrit` with condition
`is:submittable`, and set **Action: Then** to `vote`, **Label** to
`Fuchsia-Auto-Submit` (or `Commit-Queue`), and **Value** to `+1` (or `+2` for
`Commit-Queue`):

![Configuring a Gerrit Flow in the UI to vote Fuchsia-Auto-Submit+1 when the change is submittable](gerrit_flows_submittable_autosubmit.png)

Alternatively, in **Copy and Paste existing Flows**:

```none {:.devsite-disable-click-to-copy}
https://fuchsia-review.googlesource.com/c/fuchsia/+/1936169 is is:submittable -> vote Fuchsia-Auto-Submit+1
```

#### 3. Set Commit-Queue+1 at a particular time

In the **Guided Builder**, set **Condition: IF** to `Gerrit` with condition
`is:open, wait until today at 20:00 in America/Los_Angeles`, and set
**Action: Then** to `vote`, **Label** to `Commit-Queue`, and **Value** to `+1`:

![Configuring a Gerrit Flow in the UI to schedule a Commit-Queue+1 dry run at a specific time](gerrit_flows_schedule_dryrun.png)

Alternatively, in **Copy and Paste existing Flows**:

```none {:.devsite-disable-click-to-copy}
https://fuchsia-review.googlesource.com/c/fuchsia/+/1936169 is is:open, wait until today at 20:00 in America/Los_Angeles -> vote Commit-Queue+1
```

{% dynamic if user.is_googler %}

## Using Gerrit Flows via gob-curl and the Gerrit REST API {#rest-api}

You can also manage Gerrit Flows from the command line by calling the
[Gerrit Flows REST endpoints](https://gerrit-review.googlesource.com/Documentation/rest-api-changes.html#flow-endpoints){:.external}
directly using `gob-curl`.

### Condition format requirements

When calling the REST API directly, every stage `condition` **must** begin with
the canonical change URL prefix:

```none {:.devsite-disable-click-to-copy}
https://<host>-review.googlesource.com/c/<project>/+/<change_number> is <query>
```

* Always include `/c/<project>/+/<change_number>` (for example,
  `https://fuchsia-review.googlesource.com/c/fuchsia/+/1936169 is label:Presubmit-Verified+1`)
  so Gerrit evaluates the condition against the exact `<project>~<change_number>`
  primary key.
* Strip the first line (`)]}'`) from Gerrit's JSON responses before piping to
  tools like `jq` (for example, with `sed 1d`).

### Typical gob-curl REST API workflows

#### 1. When Presubmit-Verified+1 passes -> add reviewer(s)

```posix-terminal
HOST="https://fuchsia-review.googlesource.com"
PROJECT="fuchsia"
CHANGE_NUM="1936169"
CONDITION="${HOST}/c/${PROJECT}/+/${CHANGE_NUM} is label:Presubmit-Verified+1"

gob-curl -s -X POST \
  -H "Content-Type: application/json" \
  -d "{
    \"stage_expressions\": [
      {
        \"condition\": \"${CONDITION}\",
        \"action\": {
          \"name\": \"add-reviewer\",
          \"parameters\": [\"alice@google.com\"]
        }
      },
      {
        \"condition\": \"${CONDITION}\",
        \"action\": {
          \"name\": \"add-reviewer\",
          \"parameters\": [\"bob@google.com\"]
        }
      }
    ]
  }" \
  "${HOST}/a/changes/${CHANGE_NUM}/flows" | sed 1d
```

#### 2. When is:submittable -> set Fuchsia-Auto-Submit+1 or Commit-Queue+2

```posix-terminal
HOST="https://fuchsia-review.googlesource.com"
PROJECT="fuchsia"
CHANGE_NUM="1936169"
CONDITION="${HOST}/c/${PROJECT}/+/${CHANGE_NUM} is is:submittable"

gob-curl -s -X POST \
  -H "Content-Type: application/json" \
  -d "{
    \"stage_expressions\": [
      {
        \"condition\": \"${CONDITION}\",
        \"action\": {
          \"name\": \"vote\",
          \"parameters\": [\"Fuchsia-Auto-Submit+1\"]
        }
      }
    ]
  }" \
  "${HOST}/a/changes/${CHANGE_NUM}/flows" | sed 1d
```

#### 3. Set Commit-Queue+1 at a particular time

```posix-terminal
HOST="https://fuchsia-review.googlesource.com"
PROJECT="fuchsia"
CHANGE_NUM="1936169"
CONDITION="${HOST}/c/${PROJECT}/+/${CHANGE_NUM} is is:open, wait until today at 20:00 in America/Los_Angeles"

gob-curl -s -X POST \
  -H "Content-Type: application/json" \
  -d "{
    \"stage_expressions\": [
      {
        \"condition\": \"${CONDITION}\",
        \"action\": {
          \"name\": \"vote\",
          \"parameters\": [\"Commit-Queue+1\"]
        }
      }
    ]
  }" \
  "${HOST}/a/changes/${CHANGE_NUM}/flows" | sed 1d
```

#### 4. List and delete flows

```posix-terminal
HOST="https://fuchsia-review.googlesource.com"
CHANGE_NUM="1936169"

# List flows on a change:
gob-curl -s "${HOST}/a/changes/${CHANGE_NUM}/flows" | sed 1d

# Delete a flow by UUID:
FLOW_UUID="<flow-uuid>"
gob-curl -s -X DELETE "${HOST}/a/changes/${CHANGE_NUM}/flows/${FLOW_UUID}"
```

{% dynamic endif %}
