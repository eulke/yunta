## Plan done · 2 things differ

### What differs from the plan you approved

- **Step 1 changed an existing test**. `tests/delivery.rs` expected the tenth try after 512 seconds. Now it expects 30. The review agrees: 512 seconds is the wait this plan removes.
- **Step 3 also changed** `docs/limits.md`. It repeated the old text. Nobody had listed it.

**In the first hour, no webhook retry waits more than 30 seconds**

Today each wait doubles with no limit. The tenth try comes 8 and a half minutes after the ninth, and attempt 64 would break the calculation. Three customers reported it this month.

`src/retry.rs:18` · `PAY-418`

### In the first 17 minutes: 10 tries today, 38 after

```
Today  10 tries  ├┼─┼───┼──────┼──────────────┼──────── 8 min 32 s ────────┤
After  38 tries  ├┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼┼─┼─┼─┼┤
                 0                5 min            10 min           15 min
```

The first five tries land at the same moment as today.

- **Time**: **27 min** (planned 25 to 35 min)
- **Cost**: **$1.62** (planned about $1.60)
- **Touches**: **5 files** (2 not in the plan)
- **Undo**: **All of it** (nothing has left the branch)

### Before and now

| What changes | Before | Now |
| :--- | :--- | :--- |
| Longest wait between two tries<br>✓ Its proof passes | no limit | **30 seconds, then 10 min** |
| Attempt 64<br>✓ Its proof passes | would break the calculation | **waits 30 seconds** |
| Tries in 3 days, if nobody answers<br>✓ Its proof passes | 17 | **about 550** (worse) |

### How it works

Every wait already goes through one function, `retry_delay_ms`. It now takes the smaller of two numbers: the doubled wait, or 30 seconds. The doubling is checked too, so attempt 64 gives a number and not an error. After the first hour the limit becomes 10 minutes.

### Steps

1. ✓ **Cap the wait at 30 seconds, then at 10 minutes** · `src/retry.rs` · 11 min
   - Also changed `tests/delivery.rs`, an existing test
2. ✓ **Keep attempt 64 from breaking** · `src/attempt.rs` · 9 min · after 1
3. ✓ **Say it in the webhook guide** · `docs/webhooks.md` · 5 min · after 1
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

**Where does the limit live?** · step 1

- ● **One constant in the code**. Every retry goes through it, so one place covers them all.
- ○ A setting per customer. Adds a screen and a table. Nobody has asked for different limits.
- ○ A setting per server. Two servers could end up with different limits.

**What happens to an address that never answers?** · steps 1 and 3

- ● **Every 10 minutes after the first hour**. You chose this. About 550 tries in 3 days.
- ○ It keeps trying every 30 seconds. The queue already gives up after 3 days. About 8,600 tries.
- ○ It stops after 24 hours. About 2,900 tries. An outage over a weekend would lose events.

### What could go wrong

| What happens | How it shows | What is done then |
| :--- | :--- | :--- |
| A server that is coming back gets hit too often · step 1 | The dashboard shows an address that answers and then fails again. | Raise the constant. It is one line and ships in 20 minutes. |
| Another service counted on the long waits · step 1 | Its own tests fail: two services use this function. | That service keeps the old wait until its team agrees. |

### Limits

Stays the same

- The first five tries, the 3 days before giving up, and what each webhook says.

Left out

- **Spreading the tries of different customers**. It matters when many addresses fail at once. That has not happened this year.
- **An alert when an address never answers**. (leaves a risk) It adds about 10 minutes and one more file. Nobody is told today, and nobody will be after this.

Not checked

- **That no customer counts on the longer waits**. The code does not say. Support may know.

Could not read the webhooks dashboard.