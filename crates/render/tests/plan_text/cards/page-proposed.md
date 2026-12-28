## Plan

**A customer downloads any months of invoices in one file**

Support sends these files by hand: 212 requests in November, about 9 hours of work. Customers wait a day for each one.

help desk, November · `web/src/invoices/List.tsx`

### The invoices page gets one button and one small panel

```
Today                                  After  the file is ready
┌─ Invoices ────────────────────────┐  ┌─ Invoices ────────────────────────┐
│ ‹All, 2026›                       │  │ [Download]  1                     │
│ No. 4,412  29 Dec         $180.00 │  │ ‹From October to December›        │
│ No. 4,409  24 Dec          $64.00 │  │ [Make the file]  2                │
│ No. 4,398  21 Dec         $180.00 │  │ invoices.pdf, 41 invoices ↗  2    │
│ No. 4,391  17 Dec          $92.50 │  │ The link works for 7 days.  4     │
│ No. 4,377  14 Dec         $180.00 │  │ No. 4,412  29 Dec         $180.00 │
│ No. 4,370  10 Dec          $64.00 │  │ No. 4,409  24 Dec          $64.00 │
└───────────────────────────────────┘  └───────────────────────────────────┘

See it when
  there is nothing in those months
    There are no invoices from October to December. Your first one is from 3
    May.  1
  it takes long
    Still working on it. You can close this page: the link goes to your
    email.  3
  it fails
    We could not make the file. Nothing was lost. Try again, or write to
    support.  1

1  a step of the plan
```

- **Time**: **about 30 min** (estimated)
- **Cost**: **about $3** (estimated)
- **Touches**: **1 screen** (and 4 files)
- **Undo**: **All of it** (one revert, and the links already sent stop working)

> [!WARNING]
> **Look at this first**
> - **Anyone who has the link can open the file, for 7 days.** Customers forward it to their accountant, who has no account here. You decide if that is fine. See the other two ways under “Choices made for you”.

### Today and after

| What changes | Today | After |
| :--- | :--- | :--- |
| Getting three months of invoices<br>Step 2 checks it | write to support, wait a day | **about 8 seconds** |
| Support time<br>Counted again in February | 9 hours a month | **close to none** |
| The panel on a phone<br>You look at it | nothing like it | **one hand, no zoom** |

The planner found nothing here that gets worse.

### How it works

**Three new parts work beside the page, so the page never waits**

```
  Invoices page  changes   asks for the months  step 1
↓ Queue          new       holds each request  step 2
↓ Builder        new       joins the invoices into one PDF  step 2
↓ File store     as today  keeps it for 7 days  step 4
↓ Email          new       only after 30 seconds  step 3
```

**Follow one download**

- **Ana**: needs October to December for their accountant and presses Download. · step 1
- **0 s**: The panel already shows the last three months. Ana presses Make the file. · step 1
- **8 s**: 41 invoices become one PDF, one page each. The link appears in the panel. · step 2
- **30 s**: If it takes longer, Ana can leave: the link arrives by email. · step 3
- **7 days**: The link stops working and the file is deleted. · step 4

### Steps

1. **Add the button and its panel** · `web/src/invoices/List.tsx` · 16 min · 13 min to spare
2. **Build the file in the background** · `src/exports/build.rs` · 20 min
3. **Send the link by email when it takes long** · `src/mail/export_ready.rs` · 9 min · after 2
4. **Delete each file after 7 days** · `jobs/clean_exports.rs` · 6 min · after 2 · 3 min to spare

· Then review

◆ **You** approve the change before opening the pull request

```
   0                    10                    20                   30 min
1  ▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒····························
2  ███████████████████████████████████████████
3                                             ███████████████████
4                                             ▒▒▒▒▒▒▒▒▒▒▒▒▒······
◆                                                                          ◆
█ decides when it ends   ▒·· has time to spare   ◆ needs you
```

### Choices made for you

**Who can open the link?** · steps 2 and 4

- ● **Anyone who has it, for 7 days**. Accountants get it forwarded and have no account here.
- ○ Only after signing in. Safest. Accountants would keep writing to support.
- ○ Anyone, with a code. The customer tells their accountant the code. Safer, and one more thing to lose.

**What kind of file?** · step 2

- ● **One PDF, a page per invoice**. It opens on any phone and prints in order.
- ○ A folder with one PDF each. Phones open it badly.
- ○ A spreadsheet. Accountants asked for the invoices, not the numbers.

### What could go wrong

| What happens | How it shows | What is done then |
| :--- | :--- | :--- |
| The file holds an invoice of another customer · step 2 | A test builds the files of two customers at once and reads every page. | The button is turned off in a minute, and the files made that day are deleted. |
| Thousands of invoices take too long · steps 2 and 3 | A file takes over 5 minutes. | It is cut by year, and the email brings one link for each. |

### Limits

Stays the same

- The list, its filters, and what each invoice says.

Left out

- **The phone app**. It has 3% of the visits. It can use the same file later.
- **A limit on how many files one person asks for**. (leaves a risk) It adds about 5 minutes. Without it, nothing stops a thousand requests in a row.

Not checked

- **That invoices before 2021 have a PDF**. That store could not be read from here. The file lists on its first page the ones it could not find. · step 2

Could not read the invoices from before 2021.