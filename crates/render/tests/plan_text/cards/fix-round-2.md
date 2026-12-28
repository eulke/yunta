## Plan · round 2

### What your note changed

- **Choice**: Every 10 minutes after the first hour, your pick
- **Step 1**: Cap the wait at 30 seconds, then at 10 minutes
- **Step 3**: its change to `docs/webhooks.md` and how long it takes
- **Today and after**: Longest wait between two tries: 30 seconds, then 10 min, not 30 seconds
- **Today and after**: Tries in 3 days, if nobody answers: about 550, not about 8,600
- **Time and cost**: 5 min and $0.20 more
- **Also**: the first sentence, what to look at first and how it works

**In the first hour, no webhook retry waits more than 30 seconds**

Round 1 said: No webhook retry waits more than 30 seconds

Today each wait doubles with no limit. The tenth try comes 8 and a half minutes after the ninth, and attempt 64 would break the calculation. Three customers reported it this month.

`src/retry.rs:18` · `PAY-418`

### In the first 17 minutes: 10 tries today, 38 after

```
Today  10 tries  ├┼─┼───┼──────┼──────────────┼──────── 8 min 32 s ────────┤
After  38 tries  ├┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼┼─┼─┼─┼┤
       step 1    0                5 min            10 min           15 min
```

The first five tries land at the same moment as today.

- **Time**: **25 to 35 min** (was 20 to 30 min) · changed
- **Cost**: **about $1.60** (was about $1.40) · changed
- **Touches**: **3 files** (and their tests)
- **Undo**: **All of it** (one revert)

### Today and after

| What changes | Today | After |
| :--- | :--- | :--- |
| Longest wait between two tries<br>Step 1 checks it | no limit | ~~30 seconds~~ → **30 seconds, then 10 min** · changed |
| Attempt 64<br>Step 2 checks it | would break the calculation | **waits 30 seconds** |
| Tries in 3 days, if nobody answers<br>Step 1 checks it | 17 | ~~about 8,600~~ → **about 550** (worse) · changed |

### How it works · changed

Every wait already goes through one function, `retry_delay_ms`. It now takes the smaller of two numbers: the doubled wait, or 30 seconds. The doubling is checked too, so attempt 64 gives a number and not an error. After the first hour the limit becomes 10 minutes.

### Steps

1. ~~Cap the wait at 30 seconds~~ → **Cap the wait at 30 seconds, then at 10 minutes** · changed · `src/retry.rs` · 12 min
2. **Keep attempt 64 from breaking** · `src/attempt.rs` · 8 min · after 1
3. **Say it in the webhook guide** · changed · `docs/webhooks.md` · 5 min · after 1 · 3 min to spare

· Then review

◆ **You** approve the change before opening the pull request

```
   0                     10                    20                     30 min
1  ██████████████████████████
2                            ██████████████████
3                            ▒▒▒▒▒▒▒▒▒▒▒·······
·                                              ══════════════════
◆                                                                ◆
█ decides when it ends   ▒·· has time to spare   ═ the review   ◆ needs you
```

### Choices made for you

**Where does the limit live?** · step 1

- ● **One constant in the code**. Every retry goes through it, so one place covers them all.
- ○ A setting per customer. Adds a screen and a table. Nobody has asked for different limits.
- ○ A setting per server. Two servers could end up with different limits.

**What happens to an address that never answers?** · steps 1 and 3 · changed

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

- **Spreading the tries of different customers.** It matters when many addresses fail at once. That has not happened this year.
- **An alert when an address never answers.** (leaves a risk) It adds about 10 minutes and one more file. Nobody is told today, and nobody will be after this.

Not checked

- **That no customer counts on the longer waits.** The code does not say. Support may know.

Could not read the webhooks dashboard.