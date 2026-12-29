## Plan

**Invoices get their own database, and customers can pay the whole time**

Invoices fill 71% of the main database, and its nightly backup takes 5 h 40 min. If nothing changes, in March the night is too short for it.

`ops/backup.log` · `pg_stat_user_tables`

### Both databases run together until nothing depends on the old one

```
Your  Today             Write to both     Read from the     After
site                                      new one
                        1 2 3 4           5 6               7 8
Main  writes · reads    writes · reads    writes            ─
New                     writes · copies   writes · reads    writes · reads
                        ← Main
      One database      The old invoices  5% of customers   The old table is
      does everything.  are copied at     first, then all.  gone.
                        night.
                        └────────────────────────────────┘  └──────────────┘
                        One switch goes back, in a minute   No way back from
                                                            step 7

1  a step of the plan
```

- **Time**: **about 10 days** (estimated, and it asks you twice)
- **Cost**: **$11** (then $64 more a month)
- **Touches**: **2 databases** (and 9 files)
- **Undo**: **Until step 7** (one switch, in a minute)

> [!WARNING]
> **Look at these first**
> - **Nothing takes back step 7: Stop writing to the old one.** The old table misses the newest invoices. You are asked right before it. See step 7.
> - **Step 7 changes an existing test.** `tests/old_table.rs`: It counts the invoices of the new table. See step 7.
> - **No copy of the old table is kept after step 8.** Keeping one for 90 days costs $14 a month. It is not in the plan.

### Today and after

| What changes | Today | After |
| :--- | :--- | :--- |
| Nightly backup<br>The first night after step 8 shows it | 5 h 40 min | **about 1 h 50 min** |
| Main database<br>Step 8 shows it | 610 GB | **177 GB** |
| Payments that fail<br>A check pays a test invoice every minute | none | **none, also during the move** |
| Bill for databases, a month<br>From the provider’s price list | $410 | **$474** (worse) |

### How it works

**Follow one invoice, paid while the move is half done**

- **10:02:11**: A customer pays invoice 88,214.
- **10:02:11**: It is written to the old database, then to the new one. · step 2
- **10:02:12**: The page reads the old one. The customer sees it paid.
- **10:03:00**: The comparison finds it equal in both. · step 3
- **If not**: The payment stands, and the next minute copies it again. · step 3

### Steps

**Prepare**

1. **Create the new database and its tables** · `migrations/0081_invoices.sql` · day 1
2. **Write every new invoice to both** · `src/invoices/store.rs` · day 1 · after 1
3. **Compare both every minute** · `src/invoices/compare.rs` · day 1 · after 1 · 1 day to spare

**Move**

4. **Copy the 4.2 million old invoices** · `jobs/copy_invoices.rs` · days 1 to 2 · after 2

**Switch**

◆ **You** start reading from the new one · after 24 hours with no difference

5. **Read from the new one, 5% of customers first** · `config/flags.toml`, `src/invoices/read.rs` · days 3 to 5 · after 3 and 4
6. **Move the monthly report** · `src/reports/monthly.rs` · days 5 to 6 · after 5

**Clean up**

◆ **You** let go of the old table · after 4 days with no difference

**No way back from here**

7. **Stop writing to the old one** · `src/invoices/store.rs`, `tests/old_table.rs` · day 10 · after 6
8. **Delete the old table** · `migrations/0084_drop_invoices.sql` · day 10 · after 7

```
   Day 1                4                     7                     Day 10
1  ██
2    ███
3    ▒▒·········
4       ████████
◆               ───────◆
5                      ██████████████
6                                    █████
◆                                         ─────────────────────────────◆
7                                                                      ██
8                                                                        ███
█ decides when it ends   ▒·· has time to spare   ── a wait   ◆ needs you
```

### Money

What the $11 pays for

```
The agents’ work, eight steps   ████████████████████████████████████████  $7
A bigger machine for the night  ██████████████████████                    $4
of the copy  step 4
```

Then $64 more a month.

### Choices made for you

**How to move without closing?** · steps 2, 4 and 5

|  | Customers cannot pay | Way back | Work | Every month |
| :--- | :--- | :--- | :--- | :--- |
| ● **Write to both, then switch** | **never** | **a minute, until step 7** | **3 h over 10 days** | **$64 more** |
| ○ Close for one night | for 6 hours | restore the backup, 6 h | 40 min | $64 more |
| ○ The provider copies it | for 5 minutes | build it again by hand | 1 h | $210 more |

**Who reads from the new one first?** · step 5

- ● **5% of customers, all after a day**. A mistake reaches few people and shows within hours.
- ○ Everyone at once. One day less. A mistake reaches all 18,000 customers.
- ○ Only our own accounts. They have 12 invoices between them. That proves little.

### What could go wrong

| What happens | How it shows | What is done then |
| :--- | :--- | :--- |
| The two databases disagree · steps 3 and 4 | Step 3 lists every invoice that differs, each minute. | Reads stay on the old one. The difference is fixed and the copy runs again. |
| The copy slows the site down · step 4 | Pages take over 300 milliseconds. | The copy pauses by itself and goes on when the site recovers. If one night is not enough, everything moves one day. |
| The new database fails after the switch · step 5 | The check that pays a test invoice fails twice in a row. | The switch sends everyone back to the old one, in a minute. |
| Something we did not find still reads the old table · steps 5 and 7 | Step 5 counts those reads, and the count does not reach zero. | Step 7 waits, and the old table stays, until somebody finds it. |

### Limits

Stays the same

- How invoices look, their numbers, and every other table.

Left out

- **The payments table.** The same problem, but 9% of the space.
- **A copy of the old table after step 8.** (leaves a risk) It costs $14 a month for 90 days. Without it, step 8 is final.

Not checked

- **That nothing else reads invoices.** 214 files were searched. Two scripts on the finance server could not be opened. Step 5 would show it, because it counts who still reads the old table. · step 5

Could not read two scripts on the finance server.