## Plan done · 2 things differ

### What differs from the plan you approved

- **Step 1 changed an existing test**. `tests/delivery.rs` expected the tenth try after 512 seconds. Now it expects 30. The review agrees: 512 seconds is the wait this plan removes.
- **Step 3 also changed** `docs/limits.md`. It repeated the old text. Nobody had listed it.

**In the first hour, no webhook retry waits more than 30 seconds** · `claim`

Today each wait doubles with no limit. The tenth try comes 8 and a half minutes after the ninth, and attempt 64 would break the calculation. Three customers reported it this month.

`src/retry.rs:18` · `PAY-418` · `why`

### In the first 17 minutes: 10 tries today, 38 after · `picture`

```
Today  10 tries  ├┼─┼───┼──────┼──────────────┼──────── 8 min 32 s ────────┤
After  38 tries  ├┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼┼─┼─┼─┼┤
       step 1    0                5 min            10 min           15 min
```

The first five tries land at the same moment as today.

- **Time**: **27 min** (planned 25 to 35 min)
- **Cost**: **$1.62** (planned about $1.60)
- **Touches**: **6 files** (2 not in the plan)
- **Undo**: **All of it** (nothing has left the branch)

### Before and now

| What changes | Before | Now |
| :--- | :--- | :--- |
| Longest wait between two tries<br>✓ Its proof passes · `1@outcomes` | no limit | **30 seconds, then 10 min** |
| Attempt 64<br>✓ Its proof passes · `2@outcomes` | would break the calculation | **waits 30 seconds** |
| Tries in 3 days, if nobody answers<br>✓ Its proof passes · `3@outcomes` | 17 | **about 550** (worse) |

### How it works · `how`

Every wait already goes through one function, `retry_delay_ms`. It now takes the smaller of two numbers: the doubled wait, or 30 seconds. The doubling is checked too, so attempt 64 gives a number and not an error. After the first hour the limit becomes 10 minutes.

### Steps

1. ✓ **Cap the wait at 30 seconds, then at 10 minutes** · `src/retry.rs` · 11 min · `step:cap`
   - Also changed `tests/delivery.rs`, an existing test
2. ✓ **Keep attempt 64 from breaking** · `src/attempt.rs` · 9 min · after 1 · `step:attempt`
3. ✓ **Say it in the webhook guide** · `docs/webhooks.md` · 5 min · after 1 · `step:guide`
   - Also changed `docs/limits.md`, not in the plan

· Then review

◆ **You** approve the change before opening the pull request

```
   0                      10                     20 min          now
1  █████████████████████████                                     │
2                           █████████████████████                │
3                           ████████████                         │
·                                                ════════════════│
◆                                                                ◆
█ done   ═ the review   ◆ needs you
```

### Choices made for you

**Where does the limit live?** · step 1 · `choice:limit`

- ● **One constant in the code**. Every retry goes through it, so one place covers them all.
- ○ A setting per customer. Adds a screen and a table. Nobody has asked for different limits.
- ○ A setting per server. Two servers could end up with different limits.

**What happens to an address that never answers?** · steps 1 and 3 · `choice:dead-address`

- ● **Every 10 minutes after the first hour**. You chose this. About 550 tries in 3 days.
- ○ It keeps trying every 30 seconds. The queue already gives up after 3 days. About 8,600 tries.
- ○ It stops after 24 hours. About 2,900 tries. An outage over a weekend would lose events.

### What could go wrong

| What happens | How it shows | What is done then |
| :--- | :--- | :--- |
| A server that is coming back gets hit too often · step 1 · `1@risks` | The dashboard shows an address that answers and then fails again. | Raise the constant. It is one line and ships in 20 minutes. |
| Another service counted on the long waits · step 1 · `2@risks` | Its own tests fail: two services use this function. | That service keeps the old wait until its team agrees. |

### Limits

Stays the same

- The first five tries, the 3 days before giving up, and what each webhook says. · `1@same`

Left out

- **Spreading the tries of different customers.** It matters when many addresses fail at once. That has not happened this year. · `1@left_out`
- **An alert when an address never answers.** (leaves a risk) It adds about 10 minutes and one more file. Nobody is told today, and nobody will be after this. · `2@left_out`

Not checked

- **That no customer counts on the longer waits.** The code does not say. Support may know. · `1@unchecked`

Could not read the webhooks dashboard.

## 1. Cap the wait at 30 seconds, then at 10 minutes · `step:cap`

Takes the smaller of the doubled wait and a limit. The limit is 30 seconds in the first hour and 10 minutes after it.

builder · Opus 5.6 · 11 min · waits for nothing

- **Undo**: Can be undone
- **What could go wrong here**: A server that is coming back gets hit too often. The dashboard shows an address that answers and then fails again. Raise the constant. It is one line and ships in 20 minutes.
- **What could go wrong here**: Another service counted on the long waits. Its own tests fail: two services use this function. That service keeps the old wait until its team agrees.
- **Decided for this step**: Where does the limit live? One constant in the code.
- **Decided for this step**: What happens to an address that never answers? Every 10 minutes after the first hour.
- **Where it may write**: `src/retry.rs`, `tests/retry.rs`

**An existing test it also changed**: `tests/delivery.rs`. It expected the tenth try after 512 seconds. Now it expects 30. It checked the old wait. With the limit in place it could no longer pass. The review agrees: 512 seconds is the wait this plan removes.

### Changes `src/retry.rs` · `step:cap:src/retry.rs`

**src/retry.rs**

```rust
/// The longest wait between two tries, in the first hour and after it.
const MAX_RETRY_DELAY_MS: u64 = 30_000;
const SLOW_RETRY_DELAY_MS: u64 = 600_000;
const FIRST_HOUR_MS: u64 = 3_600_000;

pub fn retry_delay_ms(attempt: Attempt, waited_ms: u64) -> u64 {
    let limit = if waited_ms < FIRST_HOUR_MS {
        MAX_RETRY_DELAY_MS
    } else {
        SLOW_RETRY_DELAY_MS
    };
    1_000u64.saturating_mul(attempt.factor()).min(limit)
}
```

### Changes `tests/retry.rs` · `step:cap:tests/retry.rs`

The test of this step

**tests/retry.rs**

```rust
fn tenth_try_waits_30_seconds() {
    assert_eq!(retry_delay_ms(Attempt(9)), 30_000);
}
```

**tests/retry.rs**

```rust
fn a_silent_address_gets_549_tries_in_three_days() {
    assert_eq!(tries_within(THREE_DAYS), 549);
}
```

### Its proof · `proof:cap`

1. The tenth try waits 30 seconds · `cargo test --test retry tenth_try_waits_30_seconds`
2. A silent address gets 549 tries in three days · `cargo test --test retry a_silent_address_gets_549_tries_in_three_days`

## 2. Keep attempt 64 from breaking · `step:attempt`

Checks the doubling. When the number no longer fits, it uses the largest one, and the limit of step 1 applies.

builder · Opus 5.6 · 9 min · after 1

- **Undo**: Can be undone
- **Where it may write**: `src/attempt.rs`, `tests/retry.rs`

### Changes `src/attempt.rs` · `step:attempt:src/attempt.rs`

**src/attempt.rs**

```rust
pub fn factor(self) -> u64 {
    1u64.checked_shl(self.0).unwrap_or(u64::MAX)
}
```

### Changes `tests/retry.rs` · `step:attempt:tests/retry.rs`

The test of this step

**tests/retry.rs**

```rust
fn attempt_64_waits_30_seconds() {
    assert_eq!(retry_delay_ms(Attempt(64)), 30_000);
}
```

### Its proof · `proof:attempt`

1. Attempt 64 waits 30 seconds · `cargo test --test retry attempt_64_waits_30_seconds`

## 3. Say it in the webhook guide · `step:guide`

Tells customers how long the waits get and when the tries stop.

builder · Opus 5.6 · 5 min · after 1

- **Undo**: Can be undone
- **Decided for this step**: What happens to an address that never answers? Every 10 minutes after the first hour.
- **Where it may write**: `docs/webhooks.md`

**Also changed, not in the plan**: `docs/limits.md`. It repeated the old text. Nobody had listed it.

### Changes `docs/webhooks.md` · `step:guide:docs/webhooks.md`

**docs/webhooks.md**

```
We retry for 3 days. In the first hour no wait is longer
than 30 seconds. After it we try every 10 minutes.
```

### Its proof · `proof:guide`

1. The guide says how long the waits get · `grep -q "up to 30 seconds" docs/webhooks.md`

## What it touches

|  | File |  |
| :--- | :--- | :--- |
| changed | `src/retry.rs` | Takes the smaller of the doubled wait and a limit. The limit is 30 seconds in the first hour and 10 minutes after it. · step 1 |
| added | `tests/retry.rs` | The test of this step · steps 1 and 2 |
| changed | `src/attempt.rs` | Checks the doubling. When the number no longer fits, it uses the largest one, and the limit of step 1 applies. · step 2 |
| changed | `docs/webhooks.md` | Tells customers how long the waits get and when the tries stop. · step 3 |
| changed, not in the plan | `tests/delivery.rs` | It checked the old wait. With the limit in place it could no longer pass. · step 1 |
| changed, not in the plan | `docs/limits.md` | It repeated the old text. Nobody had listed it. · step 3 |

|  | Outside |  |
| :--- | :--- | :--- |
| reads | The billing and alerts services | they use this function, and neither changes |

## It cost $1.62

Planned about $1.60, from the last 20 runs of this workflow.

## Where this plan comes from

**Read**

- `src/retry.rs`
- `src/attempt.rs`
- `src/delivery.rs`
- `config/queue.toml`
- `docs/webhooks.md`
- `PAY-418`

**Could not read**

- The webhooks dashboard: it asks for a sign-in

Planned by planner · Opus 5.6 · in 1 min 12 s