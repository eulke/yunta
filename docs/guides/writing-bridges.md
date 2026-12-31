# Write your own bridge

A bridge connects Yunta to a tool your team uses. Write a program in any language that talks to a Yunta server over HTTP. This guide covers the requests you send from that program.

To offer the program in Settings, [write a connector](writing-connectors.md). The host manages installation, credential exchange, settings and delivery. To run the program yourself, start with a bridge token.

| You want to | The server offers |
| --- | --- |
| Have a name of your own | The name of your token, and [`bridge.register`](#say-what-it-is) |
| Bring work | [`ingestion.submit`](#bring-work), with labels and facts that the rules of the server read |
| Find your own again | [A reference](#find-a-run-again) that only your bridge reads, with the work or added to a run later |
| Act for a person | [`on_behalf_of`](#act-for-a-person) in a request, once their account is linked |
| Act by itself | [Access to a project](#act-by-itself), given to `bridge:<name>` |
| Hear what happens | [`events.since`](#hear-what-happens) and `events.ack` |

What a thread is, who reads an answer, a button, a color: all of that stays in your bridge.

## Get a name and a token

The name of the token is the name of the bridge. Use lowercase words joined by hyphens:

```sh
yunta token create tracker --role bridge_relay
```

Send each request as JSON-RPC 2.0 to `POST /rpc` of the server, with the header `Authorization: Bearer <token>`. The examples below leave out `"jsonrpc": "2.0"` and `id`, and show the `result` of the answer.

## Say what it is

Register when the program starts. People then read the title in every screen, and find there how the bridge writes its facts and its accounts. A bridge that never registers works all the same.

```json bridge
{
  "method": "bridge.register",
  "params": {
    "title": "Acme Tracker",
    "version": "1.0.0",
    "facts": {
      "board": { "title": "Board", "example": "PAY" }
    },
    "account": {
      "title": "Badge number",
      "example": "A-420",
      "hint": "Open your profile in the tracker."
    }
  }
}
```

The answer has the name the server knows you by:

```json answer
{ "name": "tracker", "title": "Acme Tracker" }
```

## Bring work

Send an item when something happens to it:

```json bridge
{
  "method": "ingestion.submit",
  "params": {
    "envelope": {
      "source": "tracker",
      "external_id": "PAY-42",
      "fingerprint": "tracker:PAY-42",
      "idempotency_key": "tracker:PAY-42:labeled-7",
      "target": { "project_id": "default", "workflow": "ship" },
      "trigger_actor": { "external_account_id": "A-420" },
      "payload": {
        "title": "Webhook retries wait too long",
        "body_markdown": "The tenth retry waits 17 minutes.",
        "labels": ["bug"],
        "facts": { "board": "PAY", "components": ["api", "worker"] }
      }
    }
  }
}
```

```json answer
{ "runs": [{ "project": "default", "workflow": "ship", "started": true }], "refused": [] }
```

- `source` is your name, and `fingerprint` starts with it. The server refuses a source or a reference of another bridge.
- `idempotency_key` names the event. Send the same key again and each place that has its run gives you that one, and only a place without one starts another. The rules are read every time, so an event you send again after you mend a rule goes where the rule says now. Any other event of the item joins the run that does its work, until that run is over and 30 minutes went by since it started. `cooldown_ms`, beside `envelope`, sets another time.
- `target` is where the work goes when no rule says. It has to be there, and both of its texts can be empty when the rules decide everything.
- `labels` and `facts` are what the rules read. A fact has a name of yours, in lowercase words joined by hyphens, and a text, or several when the item has more than one. On a server with workspaces, this rule sends the bugs of a board to a project: `{"id": "pay-bugs", "source": "tracker", "pattern": "*", "project": "payments", "workflow": "yunta/fix", "conditions": {"labels": ["bug"], "facts": {"board": "PAY"}}}`. [Rules without workspaces](ingestion-and-adoption.md#send-one-item-to-several-projects) read them too.
- `before` is the `payload` as it was, when the event changed an item that Yunta could already see. Only a rule that did not hold for it starts work, so a label added later brings its own run and repeats no other.
- `asked` is what a person wrote in a command: the `workspace`, the `project`, the `workflow` and their `words`, each only if they said it. It comes before the rules.

One item can start several runs, one for each place that needs work, so read all of `runs`. `refused` has the places without a run and why.

### Say whom to trust

Whoever caused the event and whoever wrote the item can be different people. Say what your tool knows of each, and nothing more:

- `trigger_actor` is whoever caused the event. The server finds the person their account is linked to, and the run is theirs. Leave it out for an alert that nobody caused: the item is then [the bridge's own](#act-by-itself).
- `trigger_actor.trusted` says that your tool knows them as one of the organization's own, such as a member of the repository. On a server without workspaces, it lets somebody whose account is not linked choose the project and the workflow. It is `false` unless you say otherwise.
- `content_trust` is about the words of the item. With `external_untrusted`, the default, [a person approves the run](ingestion-and-adoption.md#untrusted-input-safety---profile-untrusted-safe) before any agent reads them. Say `internal` only when nobody from outside can have written them. On a server with workspaces, that counts for the items that are the bridge's own.

## Find a run again

Write in `fingerprint` whatever finds the thing in your tool: an item, a page, a thread. Yunta keeps it as you write it and never reads it, so write one thing in the same way every time, on one line and with no space around it.

```json bridge
{
  "method": "run.list",
  "params": { "external_refs": ["tracker:PAY-42"] }
}
```

```json answer
{ "items": [{ "workflow": "ship", "external_refs": ["tracker:PAY-42"] }] }
```

The web address of the pull request that a run opens is one of its references too, so it finds the run in the same way.

Something else of your tool can become part of a run later, such as the comment you wrote about it. Add its reference to the run, and it finds the run too:

```json bridge
{
  "method": "run.link",
  "params": {
    "run_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
    "external_ref": "tracker:PAY-42/comment-17"
  }
}
```

```json answer
{ "external_refs": ["tracker:PAY-42", "tracker:PAY-42/comment-17"] }
```

## Act for a person

An administrator links the account of each person once. Accounts are compared as they are written, so write one in the same way every time:

```sh
yunta identity link tracker A-420 alice
```

From then on, put `on_behalf_of` in the `params` of a request and it is that person's. They can do what they can do in Yunta, and the log names them and the bridge that carried it. `ingestion.submit` is the one that says its person in `trigger_actor`.

```json bridge
{
  "method": "run.stop",
  "params": {
    "run_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
    "on_behalf_of": { "account": "A-420", "delivery": "comment-981" }
  }
}
```

`delivery` names what the person did in the tool. Every order to a run needs one, and each counts once: when the tool sends the same event again, the server refuses it with `delivery_seen`. A request that is refused does not use it up.

| Rule of the refusal | What to do |
| --- | --- |
| `account_not_linked` | Tell the person, where nobody else reads it, that an administrator has to link their account. |
| `delivery_seen` | The first one was applied, so nothing more. Answer your tool that the event arrived, or it sends it again. |
| `delivery_required` | Send the name of the event in `delivery`. |
| `trusted_identity_mapping` | The [organization's policy](organizations.md) does not take from a bridge an approval, a note or more of a limit. Send a link to the run. |
| `workspace_required`, `project_required` | Ask which one. `data` has the names, which only that person may read. |
| `run_not_found` | No Yunta run matches the target reference or run ID. |

Remote and bridge callers receive `[REDACTED]` for server filesystem paths in error `problem`, `fix`, and `data`, and unexpected daemon faults are scrubbed with a `fault_id` logged server-side.

## Act by itself

A request without `on_behalf_of` is your bridge's own. It can start work, read runs, and stop, resume or close the ones that one of its references names. So a monitor ends by itself the work of an alert that went away. Only a person approves.

On a server with workspaces, that reaches the projects where a [workspace](workspace-and-knowledge.md) has `bridge:<name>` among its members, as it has people and teams. A person can have the name of your bridge, and the prefix tells them apart. On a server without them it reaches every project, or the one you create the token for with `--project`.

## Hear what happens

Ask for the events after the last ones you handled, under a name that the server keeps your place with:

```json bridge
{
  "method": "events.since",
  "params": { "reader": "tracker" }
}
```

Each event has its `position`, when it happened in `at_ms`, its `kind` and its `run_id`. Handle it, and then say so:

```json bridge
{
  "method": "events.ack",
  "params": { "reader": "tracker", "cursor": 3 }
}
```

After the last event of an answer, say its `next_cursor`, also when it brings no event. It passes what your bridge may not see.

A new reader starts with what happens from then on, in the projects your bridge reaches [by itself](#act-by-itself).

- **An event can come twice**, when the program stops between the two requests. Give each message you write in the tool a name, and write it once.
- **A `position` can come again with another event**, when the server goes back to a backup. Ask with your `reader` alone, because the place the server keeps is right for its own events. Make the name of a message from the `position` and the `at_ms` of its event. Leave out what the event says: its words change when an organization hides its prices.

## What a bridge can ask

The table groups methods by whom the bridge acts for. [The reference](../reference/protocol.md) says what each one does, and [methods.json](../../crates/protocol/schemas/methods.json) has the shape of every request and answer.

| For whom | Methods |
| --- | --- |
| Itself | `bridge.register`, `ingestion.submit`, `events.since`, `events.ack`, `run.sync`, `connector.pull_request_changed`, `workspace.enabled`, `daemon.status` |
| A person | `work.submit`, `work.respond`, `work.list`, `work.diagnose`, `workspace.workflows`, `run.grant_preview`, `decision.mark_opened`, `connector.choices` |
| A person, once for each `delivery` | `decision.resolve`, `decision.note`, `run.grant`, `session.steer`, `session.interrupt`, `delivery.claim` |
| A person, once for each `delivery`, or itself on a run of its own | `run.stop`, `run.resume`, `run.close` |
| A person or itself | `run.list`, `run.get`, `run.link`, `run.thread`, `run.plan`, `run.changes`, `run.receipt`, `decision.list`, `decision.get` |

- Only a [managed repository listener](writing-connectors.md#support-pull-requests) can call `connector.pull_request_changed`, through its private connection. A bridge token alone gives no access to this method.
- `ingestion.submit` starts the work at once. On a server with workspaces, `work.submit` leaves a request that a person starts after they look at it, with `work.respond`.
- `run.resume`, `run.sync` and `decision.resolve` answer when the run pauses or ends. Send `"return_after_commit": true` to have the answer once the change is written. A start can still take seconds, so answer your tool before you ask Yunta when it waits less than that.
- `decision.resolve` takes in `option` what one entry of the decision's `menu` has there, among the ones that are `offered`. Send `"supports_criterion_scopes": true` with it when you show what each option accepts.
- `delivery.claim` uses up a delivery and changes nothing else. Ask for it before you tell a person why their command does nothing, so that they read it once.

## Write it in Rust

The crate `yunta-bridge` does all of this and what most tools need besides: signatures, deliveries that come twice, `/yunta` commands, links to a decision, and the options and the log of the program. [Its first page](../../crates/bridge/src/lib.rs) has a whole bridge. It opens your routes to whoever reaches the address, so check the signature of each event before you read it.

```toml
[dependencies]
yunta-bridge = { git = "https://github.com/eulke/yunta", tag = "v0.4.0" }
```

## Install it

Name the program `yunta-bridge-<name>`, in any language. Whoever has the file installs it and runs it like any other bridge:

```sh
yunta bridge install ./yunta-bridge-tracker
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge tracker
```

The program gets every option after its name, and the address and the token in `YUNTA_SERVER` and `YUNTA_TOKEN`. It runs as the person who starts it and reads their environment, so people should install only a bridge they trust.

[Use a bridge](bridges.md) · [Route incoming work](ingestion-and-adoption.md) · [Every method](../reference/protocol.md)
