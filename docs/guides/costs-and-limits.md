# See what a run costs and limit it

Yunta counts the tokens your agents use and shows what they cost in dollars. A run has no limit until someone sets one. You can limit the cost, the tokens, or both.

## Read the cost of a run

`yunta status <run-id>` shows what a run used so far:

```text
cost  ! $22.31 of $25  ███████████████████████████▓▓▓▓▓▓▓▓▓░░░░  $2.69 left

Model                       Tokens    Cost  In progress
────────────────────────────────────────────────────────────────────────────────
Fable 5.2, Claude Code       8.68M  $16.75
Gemini 4 Neon, Antigravity   8.19M   $5.56        $5.56
```

- **The amount** is everything the run used, of its limit when it has one. A run with no limit shows the amount alone.
- **The solid part of the bar** is what finished turns cost. The lighter part is in progress: agents are still working on it.
- **The `!`** appears when 80% of the limit is used.
- **`at least`** before an amount means that a turn ended without saying what it used.

| To see | Use |
| --- | --- |
| The cost of each step | `yunta status <run-id> --full` |
| Every run with its cost | `yunta list --runs --all`, or the list of runs in the web app, the desktop app and the terminal |
| What a workflow cost the last times | `yunta workflow usage <workflow>`, or **New run** and **Studio** while you choose a limit |
| The total of your runs, by model | `yunta stats`, or `yunta stats --workflow <workflow>` |
| The exact tokens of a run and who set each price | `yunta receipt <run-id>` |
| How much of your plan with each provider is used | `yunta provider plans`, or **Providers** in the web and desktop apps |

The header of a run shows the same amount and bar in every app. In the web and desktop apps, select it to see each provider, your plans and what the run can still use. **Record → Usage** splits the cost by model, step and session. The pull request has a **Cost** section too.

### Tokens that look like a lot

Tokens in the millions are normal. An agent sends its whole conversation again with each request, and the provider reads most of it from its cache. Yunta counts those tokens because the provider does, but a token read from the cache costs a small part of a new one. Compare runs by their cost, and look at what the last runs used before you limit tokens.

## Where the price comes from

Yunta takes the first of these that it has for the model that answered:

1. **Your price**, when the configuration sets one.
2. **The price the CLI reports.** Claude Code says what each turn cost.
3. **The published price.** Codex and Antigravity report tokens only, so Yunta multiplies them by the public price of the model.
4. **No price.** Yunta shows the tokens and adds no dollars.

`yunta provider prices` lists your models with their prices and where each one comes from. A run keeps the prices it was charged at, so a new price never changes the cost of an old run. An agent that starts others counts each one under its own model.

### If you pay for a plan

The cost is what the tokens are worth at API prices. With a Claude, ChatGPT or Google plan, nobody bills you that amount: the plan has windows, such as 5 hours or a week, and each run fills part of them. `yunta provider plans` shows how much of each window is used and when it starts again. Yunta asks the CLI for it without sending a message to a model. If a CLI does not answer, the last reading stays with its time, and Yunta says why. With an API key, you pay for what you use and there are no windows.

When a plan the run needs is at 80% or more, New run and `yunta run` in a terminal say so. The run can start anyway.

### Models with no price

`no price` means that Yunta knows the tokens and not what they cost. It happens with a model only your company has, or when a gateway gives a model a name of its own. The total then reads `$26.45 + 2.10M tokens`.

A cost limit does not count those tokens, and a start warns you about it. Set a price for the model, or limit the run by tokens.

### Set a price of your own

In the web or desktop app, open **Providers** and choose **Set price** beside the model. In a file, write dollars per million tokens in your personal configuration (`~/.yunta/config.yaml`):

```yaml
version: 1
prices:
  models:
    internal-coder-2: { input: $1, cache_read: $0.10, output: $4 }
    llama: { input: 0, output: 0 }
```

The name is an exact ID, the start of several IDs, or a family. The exact ID wins, then the longest start. Without a cache price, the cache costs the same as new input. Use `0` for a model that runs on your own machine.

A project cannot set prices. An administrator can set them for everyone in the machine or organization configuration, and then your personal prices do not apply. [Every key of `prices`](../reference/cli-and-config.md#price-keys)

### Work with no connection, or with your own list

Yunta comes with a list of prices and works with no connection. Once a day the daemon looks for a newer one: it downloads the [public list of LiteLLM](https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json) from `raw.githubusercontent.com`. The request says nothing about you, your projects or your runs. If the download fails, Yunta keeps the list it has and `yunta provider prices` says why.

- **Download it now:** run `yunta provider prices --refresh`, or choose **Update now** in **Providers**.
- **Never download it:** set `source` to `off`. Yunta keeps the prices it has.
- **Behind a proxy:** set `HTTPS_PROXY` where the daemon starts. The download trusts the certificates of your [`network.ca_bundle`](configure.md#corporate-tls-root-cas-and-upstream-proxies).
- **Use your own list:** set `source` to an `https` address that serves a file in the format of LiteLLM. It can hold only your models.

```yaml
version: 1
prices:
  source: off
```

## Set a limit

Write a cost as `$25` or `0.50`, and tokens as `600K`, `40M` or `600,000`. With both, the first one reached stops the run. To have no limit, leave both out.

| What you limit | In the web app | In the shell or a file |
| --- | --- | --- |
| One run | **New run**, the button that says **No limit** | `yunta run … --max-cost 25 --max-tokens 40M` |
| Every run | **Settings → Project → Limits → Each run** | `limits.cost_per_run`, `limits.tokens_per_run` |
| Every run of one workflow | **Studio**, with no step selected | `max_cost`, `max_tokens` at the top of the workflow |
| Each session of one step | **Studio**, on the step | `max_cost`, `max_tokens` in the step |
| Each session of any step | **Settings → Project → Limits → Each session of an agent** | `limits.cost_per_session`, `limits.tokens_per_session` |
| What a plan must leave for what comes after it | **Settings → Project → Limits → Kept for after the plan** | `limits.downstream_cost`, `limits.downstream_tokens` |
| Questions about runs, for each person in 24 hours | **Settings → Project → Limits → Side chat, each day** | `side_chat.cost_per_day`, `side_chat.tokens_per_day` |
| Each project of an organization, by run, day or month | **Settings → Server policy → Limits** | [The organization's policy](organizations.md#limit-what-projects-spend) |

The desktop app and the terminal have the same fields in New run and Settings. They show the limits of an organization, which change in the web app or with [`yunta policy save`](organizations.md#limit-what-projects-spend). A coding assistant [connected through MCP](mcp.md) can set the limit of a run when you ask for one.

A workflow can bring a limit of its own. In Fragua, each session of the step `sort` stops at $0.50.

### Choose an amount

See what the last runs cost before you limit the next one:

```sh
yunta workflow usage fragua
```

```text
Runs

000A40  ████████████████████████████████████████  $22.31 so far
0006M0  ███████                                           $3.95
0013PC  ██████                                            $3.15

Each session of a step

sort       ███                                       $0.10 to $0.43, 3 sessions
implement  ████████████████████████████████████████            $6.21, 1 session
```

### When several limits apply

- **The lowest one holds** when the configuration and the workflow both limit the run.
- **What you set for one run replaces both**, higher or lower. Write `none` to run without them: `--max-cost none`.
- **Nothing passes the limit of the organization.**
- **A run keeps the limit it started with.** A change in Settings is for the next run. A change in the organization's policy also applies to runs at work.
- **A workflow called by another one** follows the limit of the run. Its own limit for a run applies only when you start it yourself. The limits of its steps always apply.

`yunta run <workflow> --preflight` shows the limit the run would have and who set it.

## When a run reaches its limit

An agent at work when the limit is passed stops, and the run waits for you with its work saved:

```text
The run reached its limit. How should it go on?
$26.45, over the run's limit of $25.

1. Grant the run $7 more (grant)

$5   New limit $30, $3.55 left
$7   New limit $32, $5.55 left
$10  New limit $35, $8.55 left
$25  New limit $50, $23.55 left

2. Stop run (stop)
```

Choose an amount or write another one. The run goes on from the step that stopped. When a session reaches the limit of its step, the question names the step and the amount is for that step. The step then starts again with a new session, which can use all of the new limit.

An agent that ends its work past the limit keeps it, so you do not pay for it twice. The step after it is the one that asks, and a run with no step left finishes.

| Where you are | How to answer |
| --- | --- |
| Web app, desktop app or terminal | Choose an amount in the box of the run |
| Shell | `yunta decide <run-id> grant`, or `yunta decide <run-id> grant --text '$10'` |
| Slack | Choose an amount on the message and confirm it |
| GitHub or Jira | Comment `/yunta decide grant $10` |
| Coding assistant | Say how much to grant and approve it |

The final cost can be a little over the limit. A provider says what a request used when it ends, and several agents can work at once. If your rules do not allow that, set `limits.strict_budget: true`: a run with a limit of cost or tokens then does not start.

### Raise a limit before a run reaches it

```sh
yunta grant <run-id> --preview
yunta grant <run-id> '$10'
yunta grant <run-id> 10M
```

`--preview` shows what each amount would leave and grants nothing. An amount with `$` raises the cost limit, and one without it the token limit. In the web and desktop apps, select the amount in the header of the run and choose **Raise the limit**. In the terminal, press `Space`, then `g`. A run with no limit has nothing to raise. [Raise other limits, such as time or visits](recovery.md#raise-another-limit)

> [!TIP]
> Quote dollars in the shell, as `'$10'`. Without the quotes, the shell reads `$10` as a variable.

### When the project reaches a limit

An organization can limit what each project uses in a day or a month. A project that reaches it stops its runs and starts no others until the next day or month begins, in UTC. Raising the limit of a run does not help. An administrator can raise the project's limit.

Nobody resumes those runs for you. When the project has room again, resume the ones you still want.

[Every key of the limits](../reference/cli-and-config.md#limit-keys) · [Limits in a workflow](../reference/language.md#limits-of-cost-and-tokens) · [Recover a run](recovery.md)
