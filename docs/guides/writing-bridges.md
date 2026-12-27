# Write your own bridge

A bridge connects Yunta to a tool your team uses: a tracker, a chat, an alert system or one that only you have. It is a program of yours, in any language, that talks to a Yunta server over HTTP. Yunta has no list of bridges and knows nothing of the tool. [The ones for GitHub, Jira and Slack](bridges.md) use what this page describes and nothing else.

| You want to | The server offers |
| --- | --- |
| Have a name of your own | The name of your token, and [`bridge.register`](#say-what-it-is) |
| Bring work | [`ingestion.submit`](#bring-work), with labels and facts that the rules of the server read |
| Find your own again | [A reference](#find-a-run-again) that only your bridge reads |
| Act for a person | [`on_behalf_of`](#act-for-a-person) in any request, once their account is linked |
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
      "example": "A-42",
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
      "trigger_actor": { "external_account_id": "A-42", "trusted": true },
      "content_trust": "internal",
      "payload": {
        "title": "Webhook retries wait too long",
        "body_markdown": "The tenth retry waits 17 minutes.",
        "labels": ["bug"],
        "facts": { "board": "PAY" }
      }
    }
  }
}
```

```json answer
{ "runs": [{ "project": "default", "workflow": "ship", "started": true }], "refused": [] }
```

- `source` is your name, and `fingerprint` starts with it. The server refuses a source or a reference of another bridge.
- `idempotency_key` names the event. The same key again gets the runs it got, and starts only the ones that could not start before.
- `target` is where the work goes when no rule says. Leave the project and the workflow empty on a server whose rules decide it.
- `labels` and `facts` are what the rules read. A fact has a name of yours and any text. On a server with workspaces, this rule sends the bugs of a board to a project: `{"id": "pay-bugs", "source": "tracker", "pattern": "*", "project": "payments", "workflow": "yunta/fix", "conditions": {"labels": ["bug"], "facts": {"board": "PAY"}}}`. [Rules without workspaces](ingestion-and-adoption.md#send-one-item-to-several-projects) read them too.
- `content_trust` is `internal` when somebody of your organization wrote the words. With `external_untrusted`, the default, [a person approves the run](ingestion-and-adoption.md#untrusted-input-safety---profile-untrusted-safe) before any agent reads them.
- `trigger_actor` is whoever caused the event. Leave it out for an alert that nobody caused. On a server with workspaces, grant the bridge itself access to the project then, by its name.

One item can start several runs, one for each place that needs work, so read all of `runs`. `refused` has the places without a run and why.

## Find a run again

Write in `fingerprint` whatever finds the thing in your tool: an item, a page, a thread. Yunta keeps it and never reads it.

```json bridge
{
  "method": "run.list",
  "params": { "external_refs": ["tracker:PAY-42"] }
}
```

```json answer
{ "items": [{ "workflow": "ship", "work_item_fingerprint": "tracker:PAY-42" }] }
```

## Act for a person

An administrator links the account of each person once:

```sh
yunta identity link tracker A-42 alice
```

From then on, put `on_behalf_of` in the `params` of a request and it is that person's. They can do what they can do in Yunta, and the log names them and the bridge that carried it.

```json bridge
{
  "method": "run.stop",
  "params": {
    "run_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
    "on_behalf_of": { "account": "A-42", "delivery": "comment-981" }
  }
}
```

`delivery` names what the person did in the tool. Every request that changes a run needs one, and each counts once: when the tool sends the same event again, the server refuses it with `delivery_seen`.

| Rule of the refusal | What to do |
| --- | --- |
| `account_not_linked` | Tell the person, where nobody else reads it, that an administrator has to link their account. |
| `delivery_seen` | Nothing. The first one was applied. |
| `delivery_required` | Send the name of the event in `delivery`. |
| `trusted_identity_mapping` | The [organization's policy](organizations.md) does not take approvals from a bridge. Send a link to the decision. |
| `workspace_required`, `project_required` | Ask which one. `data` has the names, which only that person may read. |

## Hear what happens

Ask for the events after the last ones you handled, under a name that the server keeps your place with:

```json bridge
{
  "method": "events.since",
  "params": { "reader": "tracker" }
}
```

Each event has its `position`, its `kind` and its `run_id`. Handle it, and then say so:

```json bridge
{
  "method": "events.ack",
  "params": { "reader": "tracker", "cursor": 3 }
}
```

A new reader starts with what happens from then on. An event can come twice when the program stops between the two requests, so give each message you write in the tool a name and write it once. On a server with workspaces, a bridge gets no event of a run, because runs belong to teams.

## Write it in Rust

The crate `yunta-bridge` does all of this and what most tools need besides: signatures, deliveries that come twice, `/yunta` commands, links to a decision, and the options and the log of the program. [Its first page](../../crates/bridge/src/lib.rs) has a whole bridge.

```toml
[dependencies]
yunta-bridge = { git = "https://github.com/eulke/yunta", tag = "v0.3.0" }
```

## Install it

Name the program `yunta-bridge-<name>`, in any language. Whoever has the file installs it and runs it like any other bridge:

```sh
yunta bridge install ./yunta-bridge-tracker
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge tracker
```

The program gets every option after its name, and the address and the token in `YUNTA_SERVER` and `YUNTA_TOKEN`.

[Use a bridge](bridges.md) · [Route incoming work](ingestion-and-adoption.md) · [Every method](../reference/protocol.md)
