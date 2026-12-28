## Plan

**A customer downloads any months of invoices in one file** · `claim`

Support sends these files by hand: 212 requests in November, about 9 hours of work. Customers wait a day for each one.

help desk, November · `web/src/invoices/List.tsx` · `why`

### The invoices page gets one button and one small panel · `picture`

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
> - **Anyone who has the link can open the file, for 7 days.** Customers forward it to their accountant, who has no account here. You decide if that is fine. See the other two ways under “Choices made for you”. · `1@look_first`

### Today and after

| What changes | Today | After |
| :--- | :--- | :--- |
| Getting three months of invoices<br>Step 2 checks it · `1@outcomes` | write to support, wait a day | **about 8 seconds** |
| Support time<br>Counted again in February · `2@outcomes` | 9 hours a month | **close to none** |
| The panel on a phone<br>You look at it · `3@outcomes` | nothing like it | **one hand, no zoom** |

The planner found nothing here that gets worse.

### How it works · `how`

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

1. **Add the button and its panel** · `web/src/invoices/List.tsx` · 16 min · 13 min to spare · `step:panel`
2. **Build the file in the background** · `src/exports/build.rs` · 20 min · `step:build`
3. **Send the link by email when it takes long** · `src/mail/export_ready.rs` · 9 min · after 2 · `step:email`
4. **Delete each file after 7 days** · `jobs/clean_exports.rs` · 6 min · after 2 · 3 min to spare · `step:clean`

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

**Who can open the link?** · steps 2 and 4 · `choice:link`

- ● **Anyone who has it, for 7 days**. Accountants get it forwarded and have no account here.
- ○ Only after signing in. Safest. Accountants would keep writing to support.
- ○ Anyone, with a code. The customer tells their accountant the code. Safer, and one more thing to lose.

**What kind of file?** · step 2 · `choice:file`

- ● **One PDF, a page per invoice**. It opens on any phone and prints in order.
- ○ A folder with one PDF each. Phones open it badly.
- ○ A spreadsheet. Accountants asked for the invoices, not the numbers.

### What could go wrong

| What happens | How it shows | What is done then |
| :--- | :--- | :--- |
| The file holds an invoice of another customer · step 2 · `1@risks` | A test builds the files of two customers at once and reads every page. | The button is turned off in a minute, and the files made that day are deleted. |
| Thousands of invoices take too long · steps 2 and 3 · `2@risks` | A file takes over 5 minutes. | It is cut by year, and the email brings one link for each. |

### Limits

Stays the same

- The list, its filters, and what each invoice says. · `1@same`

Left out

- **The phone app.** It has 3% of the visits. It can use the same file later. · `1@left_out`
- **A limit on how many files one person asks for.** (leaves a risk) It adds about 5 minutes. Without it, nothing stops a thousand requests in a row. · `2@left_out`

Not checked

- **That invoices before 2021 have a PDF.** That store could not be read from here. The file lists on its first page the ones it could not find. · step 2 · `1@unchecked`

Could not read the invoices from before 2021.

## 1. Add the button and its panel · `step:panel`

A button over the list opens a panel with two months to choose. It also draws the three cases that go wrong.

builder · Opus 5.6 · 16 min · waits for nothing

- **Undo**: Can be undone
- **Where it may write**: `web/src/invoices/**`

### Changes `web/src/invoices/List.tsx` · `step:panel:web/src/invoices/List.tsx`

**web/src/invoices/List.tsx**

```typescript
<Filters />
<Download months={lastThree} />
```

### Changes `web/src/invoices/Download.test.tsx` · `step:panel:web/src/invoices/Download.test.tsx`

The test of this step

**web/src/invoices/Download.test.tsx**

```typescript
await press("Download"); await press("Make the file");
expect(screen.getByRole("link")).toHaveText("invoices.pdf")
```

### Its proof · `proof:panel`

1. The panel gives a link to the file · `npx vitest run Download`

## 2. Build the file in the background · `step:build`

Puts the request in a queue and joins the invoices into one PDF. The page never waits for it.

builder · Opus 5.6 · 20 min · waits for nothing

- **Undo**: Can be undone
- **What could go wrong here**: The file holds an invoice of another customer. A test builds the files of two customers at once and reads every page. The button is turned off in a minute, and the files made that day are deleted.
- **What could go wrong here**: Thousands of invoices take too long. A file takes over 5 minutes. It is cut by year, and the email brings one link for each.
- **Decided for this step**: Who can open the link? Anyone who has it, for 7 days.
- **Decided for this step**: What kind of file? One PDF, a page per invoice.
- **Where it may write**: `src/exports/**`, `tests/exports.rs`

### Changes `src/exports/build.rs` · `step:build:src/exports/build.rs`

**src/exports/build.rs**

```rust
for invoice in store.of(customer).between(from, to) {
    pdf.append(invoice.page()?);
}
```

### Changes `tests/exports.rs` · `step:build:tests/exports.rs`

The test of this step

**tests/exports.rs**

```rust
assert_eq!(pages_of(file), 41);
```

### Its proof · `proof:build`

1. 41 invoices become 41 pages · `cargo test --test exports builds_41_pages`

## 3. Send the link by email when it takes long · `step:email`

After 30 seconds the panel says so, and the link goes by email.

builder · Opus 5.6 · 9 min · after 2

- **Undo**: Can be undone
- **What could go wrong here**: Thousands of invoices take too long. A file takes over 5 minutes. It is cut by year, and the email brings one link for each.
- **Where it may write**: `src/mail/export_ready.rs`, `tests/exports.rs`

### Changes `src/mail/export_ready.rs` · `step:email:src/mail/export_ready.rs`

**src/mail/export_ready.rs**

```rust
if started.elapsed() > PATIENCE { mail.send(link)?; }
```

### Changes `tests/exports.rs` · `step:email:tests/exports.rs`

The test of this step

**tests/exports.rs**

```rust
assert_eq!(mails_sent_after(31), 1);
```

### Its proof · `proof:email`

1. One email goes out when it takes over 30 seconds · `cargo test --test exports emails_after_30_seconds`

## 4. Delete each file after 7 days · `step:clean`

A daily job deletes the files older than 7 days, and their links with them.

builder · Opus 5.6 · 6 min · after 2

- **Undo**: Can be undone
- **Decided for this step**: Who can open the link? Anyone who has it, for 7 days.
- **Where it may write**: `jobs/clean_exports.rs`, `tests/exports.rs`

### Changes `jobs/clean_exports.rs` · `step:clean:jobs/clean_exports.rs`

**jobs/clean_exports.rs**

```rust
exports.older_than(days(7)).delete().await?;
```

### Changes `tests/exports.rs` · `step:clean:tests/exports.rs`

The test of this step

**tests/exports.rs**

```rust
assert!(open(link_from(8.days_ago())).is_gone());
```

### Its proof · `proof:clean`

1. A link from 8 days ago no longer opens · `cargo test --test exports link_ends_after_7_days`

## What it touches

|  | File |  |
| :--- | :--- | :--- |
| changes | `web/src/invoices/List.tsx` | A button over the list opens a panel with two months to choose. It also draws the three cases that go wrong. · step 1 |
| changes | `web/src/invoices/Download.test.tsx` | The test of this step · step 1 |
| changes | `src/exports/build.rs` | Puts the request in a queue and joins the invoices into one PDF. The page never waits for it. · step 2 |
| new | `tests/exports.rs` | The test of this step · steps 2, 3 and 4 |
| changes | `src/mail/export_ready.rs` | After 30 seconds the panel says so, and the link goes by email. · step 3 |
| changes | `jobs/clean_exports.rs` | A daily job deletes the files older than 7 days, and their links with them. · step 4 |

|  | Outside |  |
| :--- | :--- | :--- |
| changes | The invoices page | one button and one panel · step 1 |
| new | An email to the customer | only when the file takes long · step 3 |

## About $3

Estimated by the planner.

## Where this plan comes from

**Read**

- web/src/invoices (9 files)
- `src/exports`
- the help desk, November

**Could not read**

- The invoices from before 2021

Planned by planner · Opus 5.6 · in 1 min 12 s