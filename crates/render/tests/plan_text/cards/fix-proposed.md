## Plan

**No webhook retry waits more than 30 seconds**

Today each wait doubles with no limit. The tenth try comes 8 and a half minutes after the ninth, and attempt 64 would break the calculation. Three customers reported it this month.

`src/retry.rs:18` · `PAY-418`

### In the first 17 minutes: 10 tries today, 38 after

```
Today  10 tries  ├┼─┼───┼──────┼──────────────┼──────── 8 min 32 s ────────┤
After  38 tries  ├┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼┼─┼─┼─┼┼─┼─┼─┼┼─┼─┼┼─┼─┼─┼┤
       step 1    0                5 min            10 min           15 min
```

The first five tries land at the same moment as today.

- **Time**: **20 to 30 min** (from 20 past runs)
- **Cost**: **about $1.40** (to build, from past runs)
- **Touches**: **3 files** (and their tests)
- **Undo**: **All of it** (one revert)

> [!WARNING]
> **Look at this first**
> - **An address that never answers gets about 8,600 tries in 3 days. Today it gets 17.** The plan accepts it. Only you know if your customers’ servers can take that. See the other two ways under “Choices made for you”.

### Today and after

| What changes | Today | After |
| :--- | :--- | :--- |
| Longest wait between two tries<br>Step 1 checks it | no limit | **30 seconds** |
| Attempt 64<br>Step 2 checks it | would break the calculation | **waits 30 seconds** |
| Tries in 3 days, if nobody answers<br>Worked out, not tested | 17 | **about 8,600** (worse) |

### How it works

Every wait already goes through one function, `retry_delay_ms`. It now takes the smaller of two numbers: the doubled wait, or 30 seconds. The doubling is checked too, so attempt 64 gives a number and not an error.

### Steps

1. **Cap the wait at 30 seconds** · `src/retry.rs` · 9 min
2. **Keep attempt 64 from breaking** · `src/attempt.rs` · 8 min · after 1
3. **Say it in the webhook guide** · `docs/webhooks.md` · 4 min · after 1 · 4 min to spare

· Then review

◆ **You** approve the change before opening the pull request

```
   0                        10                       20 min
1  ██████████████████████
2                        ████████████████████
3                        ▒▒▒▒▒▒▒▒▒▒··········
·                                            ════════════════════
◆                                                                ◆
█ decides when it ends   ▒·· has time to spare   ═ the review   ◆ needs you
```

### Choices made for you

**Where does the limit live?** · step 1

- ● **One constant in the code**. Every retry goes through it, so one place covers them all.
- ○ A setting per customer. Adds a screen and a table. Nobody has asked for different limits.
- ○ A setting per server. Two servers could end up with different limits.

**What happens to an address that never answers?** · steps 1 and 3

- ● **It keeps trying every 30 seconds**. The queue already gives up after 3 days. About 8,600 tries.
- ○ Every 10 minutes after the first hour. About 550 tries in 3 days. One more rule to explain to customers.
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