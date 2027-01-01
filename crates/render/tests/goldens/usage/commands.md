<!-- yunta status 000A40 -->
# run 000A40 (fragua)

`running` `1 of 2 steps done`

Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow

**cost**: `█████████████▓▓▓▓▓░░` $22.31 of $25, $2.69 left

| Model | Tokens | Cost | In progress |
| :--- | ---: | ---: | ---: |
| **Fable 5.2, Claude Code** | 8.68M | $16.75 |  |
| **Gemini 4 Neon, Antigravity** | 8.19M | $5.56 | $5.56 |

- **id**: `01JABCDEFGHJKMNPQRST000A40`
- **base**: `4f1c2ab`
- **head**: `9be0d31`
- **revision**: 214

## Sessions

| Step or role | Model | State |
| :--- | :--- | :--- |
| **sort** | Haiku 5.5 | closed |
| **plan** | Fable 5.2 | closed |
| **implement** | Gemini 4 Neon | running |

## Route

| Node | State | Visits |
| :--- | :--- | :--- |
| **plan** | done | 1 |
| **implement** | running | 1 |

<!-- yunta status 000A40 --full -->
# run 000A40 (fragua)

`running` `1 of 2 steps done`

Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow

**cost**: `█████████████▓▓▓▓▓░░` $22.31 of $25, $2.69 left

| Model | Tokens | Cost | In progress |
| :--- | ---: | ---: | ---: |
| **Fable 5.2, Claude Code** | 8.68M | $16.75 |  |
| **Gemini 4 Neon, Antigravity** | 8.19M | $5.56 | $5.56 |

- **id**: `01JABCDEFGHJKMNPQRST000A40`
- **base**: `4f1c2ab`
- **head**: `9be0d31`
- **revision**: 214

## Sessions

| Step or role | Model | Cost | State |
| :--- | :--- | ---: | :--- |
| **sort** | Haiku 5.5 | $0.43 | closed |
| **plan** | Fable 5.2 | $4.10 | closed |
| **implement** | Gemini 4 Neon | $1.12 | running |

## Cost by step

|  |  |  |
| :--- | :--- | ---: |
| implement | `████████████` | $17.51 |
| plan | `███` | $4.37 |
| sort | `█` | $0.43 |

## Route

| Node | State | Visits |
| :--- | :--- | :--- |
| **plan** | done | 1 |
| **implement** | running | 1 |

<!-- yunta status 000A40 --full, with prices hidden -->
# run 000A40 (fragua)

`running` `1 of 2 steps done`

Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow

**used**: `█████████████▓▓▓▓▓░░` 89% of its limit

| Model | Tokens | In progress |
| :--- | ---: | ---: |
| **Fable 5.2, Claude Code** | 8.68M |  |
| **Gemini 4 Neon, Antigravity** | 8.19M | 8.19M |

- **id**: `01JABCDEFGHJKMNPQRST000A40`
- **base**: `4f1c2ab`
- **head**: `9be0d31`
- **revision**: 214

## Sessions

| Step or role | Model | Used | State |
| :--- | :--- | ---: | :--- |
| **sort** | Haiku 5.5 | 210K tokens | closed |
| **plan** | Fable 5.2 | 210K tokens | closed |
| **implement** | Gemini 4 Neon | 22% | running |

## Used by step

|  |  |  |
| :--- | :--- | ---: |
| implement | `████████████` | 210K tokens |
| plan | `████████████` | 210K tokens |
| sort | `████████████` | 210K tokens |

## Route

| Node | State | Visits |
| :--- | :--- | :--- |
| **plan** | done | 1 |
| **implement** | running | 1 |

<!-- yunta status 0013PC, which its project's limit stopped -->
# run 0013PC (fragua)

`stopped` `1 of 2 steps done`

Keep the retry queue after a restart

**cost**: $3.15

| Model | Tokens | Cost |
| :--- | ---: | ---: |
| **Fable 5.2, Claude Code** | 2.05M | $3.15 |

- **id**: `01JABCDEFGHJKMNPQRST0013PC`
- **base**: `4f1c2ab`
- **head**: `9be0d31`
- **revision**: 214
- **stopped**: The project reached its daily limit: $100.40, over the project's limit of $100 a day
- **starts again**: 2026-12-28 00:00 UTC

## Route

| Node | State | Visits |
| :--- | :--- | :--- |
| **plan** | done | 1 |
| **implement** | stopped | 1 |

<!-- yunta run fragua, while it goes on -->
**000A40  fragua  implement**: `█████████████▓▓▓▓▓░░` $22.31 of $25

<!-- yunta list --runs -->
# Runs

## Needs you 1

| Run | State | Workflow | Summary | Cost |
| :--- | :--- | :--- | :--- | ---: |
| 0013PC | needs you | fragua | Keep the retry queue after a restart | ! $3.15 |

## Running 1

| Run | State | Workflow | Summary | Cost |
| :--- | :--- | :--- | :--- | ---: |
| 000A40 | running | fragua | Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow | ! $22.31 |

## Finished and closed 1

| Run | State | Workflow | Summary | Cost |
| :--- | :--- | :--- | :--- | ---: |
| 00002Q | finished | fragua | Say in the guide when the wait stops growing | $0.30 |

<!-- yunta receipt 000A40 -->
# Run receipt

- **cost**: $26.45 at API prices
- **cache**: 25,888,473 tokens read again, for $4.28

| Model | Tokens | Cost | Price |
| :--- | ---: | ---: | :--- |
| **Fable 5.2, Claude Code** | 8,679,906 | $16.75 | reported |
| **Gemini 4 Neon, Antigravity** | 18,442,094 | $9.69 | published |

- **run**: `01JABCDEFGHJKMNPQRST000A40`
- **through seq**: 1
- **log digest**: `sha256:c1f1acdbf00d6518c65142344db3e7779953c0db907ee053ce83971dc1b359f3`
- **delivered**: `0123456789abcdef0123456789abcdef01234567`
- **sessions**: 2
- **model**: Fable 5.2
- **model**: Gemini 4 Neon

<!-- yunta receipt, with a turn that said nothing and a model with no price -->
# Run receipt

- **cost**: at least $27.65 and 2.10M tokens with no price, at API prices
- **cache**: 25,888,473 tokens read again, for $4.28

| Model | Tokens | Cost | Price |
| :--- | ---: | ---: | :--- |
| **Fable 5.2, Claude Code** | 8,709,906 | $17.95 | reported and published |
| **Gemini 4 Neon, Antigravity** | 18,442,094 | $9.69 | published |
| **internal-coder-2** | 2,100,000 | no price |  |

- **run**: `01JABCDEFGHJKMNPQRST000A40`
- **through seq**: 1
- **log digest**: `sha256:c1f1acdbf00d6518c65142344db3e7779953c0db907ee053ce83971dc1b359f3`
- **delivered**: `0123456789abcdef0123456789abcdef01234567`
- **sessions**: 2
- **model**: Fable 5.2
- **model**: Gemini 4 Neon
- **unsettled turn 214**: used at least $1.20, and never said what it used in all

<!-- yunta receipt, of a model that costs nothing -->
# Run receipt

- **cost**: $0.00 at API prices
- **cache**: 7,912,807 tokens read again, for $0.00

| Model | Tokens | Cost | Price |
| :--- | ---: | ---: | :--- |
| **Fable 5.2, Claude Code** | 8,679,906 | $0.00 | yours |

- **run**: `01JABCDEFGHJKMNPQRST000A40`
- **through seq**: 1
- **log digest**: `sha256:c1f1acdbf00d6518c65142344db3e7779953c0db907ee053ce83971dc1b359f3`
- **delivered**: `0123456789abcdef0123456789abcdef01234567`
- **sessions**: 1
- **model**: Fable 5.2

<!-- yunta receipt, with prices hidden -->
# Run receipt

- **tokens**: 27,122,000
- **cache**: 25,888,473 tokens read again

| Model | Tokens |
| :--- | ---: |
| **Gemini 4 Neon, Antigravity** | 18,442,094 |
| **Fable 5.2, Claude Code** | 8,679,906 |

- **run**: `01JABCDEFGHJKMNPQRST000A40`
- **through seq**: 1
- **log digest**: `sha256:c1f1acdbf00d6518c65142344db3e7779953c0db907ee053ce83971dc1b359f3`
- **delivered**: `0123456789abcdef0123456789abcdef01234567`
- **sessions**: 2
- **model**: Fable 5.2
- **model**: Gemini 4 Neon

<!-- the body of a pull request, with one provider that a plan pays -->
## Cost: $16.75

At API prices, not billed by your plans. 1 session.

| Model | Tokens | Cost | Share of the cost |
| :--- | ---: | ---: | :--- |
| Fable 5.2, Claude Code | 8.68M | $16.75 | `████████████` 100% |

<!-- the body of a pull request, with one provider that a key pays -->
## Cost: $16.75

Billed to your API key, 1 session.

| Model | Tokens | Cost | Share of the cost |
| :--- | ---: | ---: | :--- |
| Fable 5.2, Claude Code | 8.68M | $16.75 | `████████████` 100% |

<!-- the body of a pull request, of a model that costs nothing -->
## Cost: $0.00

At API prices, 1 session.

| Model | Tokens | Cost | Share of the tokens |
| :--- | ---: | ---: | :--- |
| Fable 5.2, Claude Code | 8.68M | $0.00 | `████████████` 100% |

<!-- the body of a pull request, with two providers -->
## Cost: $26.45

At API prices, 2 sessions.

| Model | Tokens | Cost | Share of the cost |
| :--- | ---: | ---: | :--- |
| Fable 5.2, Claude Code | 8.68M | $16.75 | `████████` 63% |
| Gemini 4 Neon, Antigravity | 18.4M | $9.69 | `████` 37% |

<!-- the body of a pull request, with gaps -->
## Cost: at least $27.65 and 2.10M tokens with no price

At API prices, 2 sessions.

| Model | Tokens | Cost | Share of the cost |
| :--- | ---: | ---: | :--- |
| Fable 5.2, Claude Code | 8.71M | $17.95 | `████████` 65% |
| Gemini 4 Neon, Antigravity | 18.4M | $9.69 | `████` 35% |
| internal-coder-2 | 2.10M | no price |  |

<!-- the body of a pull request, with prices hidden -->
## Usage

27.1M tokens, 2 sessions.

| Model | Tokens | Share of the tokens |
| :--- | ---: | :--- |
| Gemini 4 Neon, Antigravity | 18.4M | `████████` 68% |
| Fable 5.2, Claude Code | 8.68M | `████` 32% |

<!-- the comment on the issue of a run that ended -->
# Run receipt

- **run**: `01JABCDEFGHJKMNPQRST000A40`
- **through seq**: 1
- **log digest**: `sha256:c1f1acdbf00d6518c65142344db3e7779953c0db907ee053ce83971dc1b359f3`
- **delivered**: `0123456789abcdef0123456789abcdef01234567`
- **sessions**: 2
- **model**: Fable 5.2
- **model**: Gemini 4 Neon

## Cost: $26.45

At API prices, 2 sessions.

| Model | Tokens | Cost | Share of the cost |
| :--- | ---: | ---: | :--- |
| Fable 5.2, Claude Code | 8.68M | $16.75 | `████████` 63% |
| Gemini 4 Neon, Antigravity | 18.4M | $9.69 | `████` 37% |

<!-- the comment on the issue of a run that ended, with prices hidden -->
# Run receipt

- **run**: `01JABCDEFGHJKMNPQRST000A40`
- **through seq**: 1
- **log digest**: `sha256:c1f1acdbf00d6518c65142344db3e7779953c0db907ee053ce83971dc1b359f3`
- **delivered**: `0123456789abcdef0123456789abcdef01234567`
- **sessions**: 2
- **model**: Fable 5.2
- **model**: Gemini 4 Neon

## Usage

27.1M tokens, 2 sessions.

| Model | Tokens | Share of the tokens |
| :--- | ---: | :--- |
| Gemini 4 Neon, Antigravity | 18.4M | `████████` 68% |
| Fable 5.2, Claude Code | 8.68M | `████` 32% |

<!-- yunta stats -->
$33.55 in 3 runs, 36 sessions

|  |  |  |
| :--- | :--- | ---: |
| Fable 5.2 | `████████████` | $20.70 |
| Gemini 4 Neon | `███████` | $12.85 |

Wall clock: 7h 2m

<!-- yunta stats, with prices hidden -->
36.2M tokens in 3 runs, 36 sessions

|  |  |  |
| :--- | :--- | ---: |
| Gemini 4 Neon | `████████████` | 24.3M tokens |
| Fable 5.2 | `██████` | 11.9M tokens |

Wall clock: 7h 2m

<!-- yunta stats, with nothing used -->
No usage recorded in 0 runs, 0 sessions.

<!-- a run that reached its limit -->
# Decision 01JABCDEFGHJKMNPQRSTVWXY03 (limit, waiting for an answer, node implement)

The run reached its limit. How should it go on?
$26.45, over the run's limit of $25.

## options

1. Grant the run $7 more (grant)

- **$5**: New limit $30, $3.55 left
- **$7**: New limit $32, $5.55 left
- **$10**: New limit $35, $8.55 left
- **$25**: New limit $50, $23.55 left

2. Stop run (stop)

<!-- a plan that may not fit -->
# Decision 01JABCDEFGHJKMNPQRSTVWXY03 (outside plan, waiting for an answer, node implement)

Let step 2 change src/worker.rs?
The worker has a wait of its own.

## the plan may not fit

$9.40 left. At the average so far, the 4 steps that did not start may use about $11.20.

**cost**: `████████████╌╌╌╌╌╌┃╌` $15.60 of $25, $9.40 left

## options

1. Stop run (stop)

<!-- /yunta status, in a chat -->
Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow

Working on implement

`█████████████▓▓▓▓▓░░` $22.31 of $25, $2.69 left

<!-- /yunta status, in a chat, with prices hidden -->
Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow

Working on implement

`█████████████▓▓▓▓▓░░` 89% of its limit

<!-- a run that reached its limit, in a chat -->
# implement · VWXY01

The run reached its limit. How should it go on? $26.45, over the run's limit of $25.

1. Grant the run $7 more (grant) · New limit $32, $5.55 left

2. Stop run (stop)

## You can grant

- $5: New limit $30, $3.55 left
- $7: New limit $32, $5.55 left
- $10: New limit $35, $8.55 left
- $25: New limit $50, $23.55 left

<!-- yunta grant 000A40 --preview -->
# Raise a limit

- **limit**: cost of the run
- **used**: $26.45 of $25

## You can grant

- **$5**: New limit $30, $3.55 left
- **$7**: New limit $32, $5.55 left
- **$10**: New limit $35, $8.55 left
- **$25**: New limit $50, $23.55 left

Nothing is granted yet.

<!-- yunta grant 000A40 '$12' --preview -->
# Raise a limit

- **limit**: cost of the run
- **used**: $26.45 of $25

## You can grant

- **$5**: New limit $30, $3.55 left
- **$7**: New limit $32, $5.55 left
- **$10**: New limit $35, $8.55 left
- **$25**: New limit $50, $23.55 left

## Grant the run $12 more

New limit $37, $10.55 left

Nothing is granted yet.

<!-- yunta grant 000A40 twelve --preview -->
# Raise a limit

- **limit**: cost of the run
- **used**: $26.45 of $25

## You can grant

- **$5**: New limit $30, $3.55 left
- **$7**: New limit $32, $5.55 left
- **$10**: New limit $35, $8.55 left
- **$25**: New limit $50, $23.55 left

> [!CAUTION]
> **`twelve` is not an amount: write it like `$7` or `0.50`**

Nothing is granted yet.

<!-- yunta grant 000A40 --preview, with prices hidden -->
# Raise a limit

- **limit**: cost of the run
- **used**: 105% of its limit

There is no amount to propose while prices are hidden. Write yours.

Nothing is granted yet.

<!-- yunta provider prices -->
# Prices

For a million tokens.

## Claude Code

Reported by Claude Code

| Model | New input | Cache read | Cache write | Output |
| :--- | ---: | ---: | ---: | ---: |
| **Fable 5.2** | $8 | $0.20 | $10 or $16 | $40 |

## Codex

Published price

| Model | New input | Cache read | Cache write | Output |
| :--- | ---: | ---: | ---: | ---: |
| **GPT 6.2 Sol** | $2 | $0.10 | $2.50 | $10 |
| **GPT 6.2 Sol, over 272K** | $4 | $0.20 | $5 | $15 |

## Antigravity

Published price

| Model | New input | Cache read | Cache write | Output |
| :--- | ---: | ---: | ---: | ---: |
| **Gemini 4 Neon** | $3 | $0.15 | none | $15 |

## kiln

No price

- internal-coder-2

## local

Your price

| Model | New input | Cache read | Cache write | Output |
| :--- | ---: | ---: | ---: | ---: |
| **qwen4-coder** | $0 | $0 | $0 | $0 |

Published prices, updated 2026-12-27 12:00 UTC.

<!-- yunta provider prices, before any model is known -->
# Prices

The models of your agent profiles show here once Yunta has listed them, and the ones your runs use.

Published prices, updated 2026-12-27 12:00 UTC.

<!-- yunta provider prices, with prices hidden and an old list -->
# Prices

## Claude Code

Reported by Claude Code

- Fable 5.2

## Codex

Published price

- GPT 6.2 Sol

## Antigravity

Published price

- Gemini 4 Neon

## kiln

No price

- internal-coder-2

## local

Your price

- qwen4-coder

Your organization hides prices.

Published prices, as they came with this version of Yunta.

Yunta looks for no newer ones: the configuration has `prices.source: off`.

> [!CAUTION]
> **The newest prices did not arrive: the server did not answer**

<!-- yunta provider plans -->
# Your plans

## Claude Code

Signed in with a plan

|  |  |  |
| :--- | :--- | ---: |
| 5 hours | `███████` | 62% used, starts again 2026-12-27 18:00 UTC |
| Week | `█████` | 41% used, starts again 2027-01-01 18:00 UTC |
| Week, Fable | `██████████` | ! 84% used, starts again 2027-01-01 18:00 UTC |

Read 2026-12-27 12:00 UTC

## Codex

Signed in with an API key

An API key has no windows: it pays what it uses.

## Antigravity

Nobody has asked it yet what is left.

## local-agent

Yunta does not know how to ask it what is left.

## Claude Code (work)

Claude Code (work) did not answer in time.

## Codex (spare)

It is not installed, so nobody can ask it what is left.

<!-- yunta workflow usage fragua -->
# What the last runs used

## Runs

|  |  |  |
| :--- | :--- | ---: |
| 000A40 | `████████████` | $22.31 so far |
| 0006M0 | `██` | $3.95 |
| 0013PC | `██` | $3.15 |

## Each session of a step

|  |  |  |
| :--- | :--- | ---: |
| sort | `█` | $0.10 to $0.43, 3 sessions |
| implement | `████████████` | $6.21, 1 session |

<!-- yunta workflow usage fragua, with prices hidden -->
# What the last runs used

## Runs

|  |  |  |
| :--- | :--- | ---: |
| 000A40 | `████████████` | 1.00M tokens so far |
| 0006M0 | `████████████` | 1.00M tokens |
| 0013PC | `████████████` | 1.00M tokens |

## Each session of a step

|  |  |  |
| :--- | :--- | ---: |
| sort | `████████████` | 1.00M tokens, 3 sessions |
| implement | `████████████` | 1.00M tokens, 1 session |

<!-- yunta run fragua --preflight -->
# Preflight: fragua

- **status**: ready for inputs
- **base**: `4f1c2ab`

## Models for this run

- **sort**: builder is not declared

- **limit**: $25, set by the workflow · 40M tokens, set for this run

warning: Claude Code, Week, Fable: 84% used, starts again 2027-01-01 18:00 UTC

`yunta provider plans` says what is left of each plan.

<!-- yunta metrics summary -->
# Factory health metrics

## Economics

- **cost**: $1,244 + 2.10M tokens
- **tokens**: 812M
- **read from the cache**: 96.2%
- **average cost of a run**: $7.41

<!-- yunta policy status -->
# Organization policy

- **active**: yes
- **gateway**: disabled
- **metrics allowed**: yes
- **learning allowed**: yes
- **no self approval**: no
- **each run**: $50
- **each project, a day**: $100
- **each project, a month**: $1,500 or 900M tokens
- **ends**: 2026-01-01T00:00:00Z

## Closest to its limit

**shop today**: `████████▓▓░░░░░░░░░░` $47.50 of $100, $52.50 left

**shop this month**: `████████████████▓░░░` $1,244 of $1,500, $256 left

<!-- yunta policy status, with prices hidden -->
# Organization policy

- **active**: yes
- **gateway**: disabled
- **metrics allowed**: yes
- **learning allowed**: yes
- **no self approval**: no
- **each run**: no limit of tokens
- **each project, a day**: no limit of tokens
- **each project, a month**: 900M tokens
- **ends**: 2026-01-01T00:00:00Z

Your organization hides prices.

## Closest to its limit

**shop today**: `████████▓░░░░░░░░░░░` 47% of its limit

**shop this month**: `████████████████░░░░` 82% of its limit
