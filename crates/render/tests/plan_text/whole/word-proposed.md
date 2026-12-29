## Plan

**The invoice button says what it does** · `claim`

“Submit” does not tell people that the invoice leaves for the customer. Support explains it about twice a week.

`web/src/invoices/Form.tsx:88` · `why`

### One word changes, in one place · `picture`

```
Submit  →  Send invoice
```

A test reads the button and fails today.

- **Time**: **about 4 min** (estimated)
- **Cost**: **about $0.15** (estimated)
- **Touches**: **1 screen** (and 1 file)
- **Undo**: **All of it** (until you ship)

### Steps

1. **Change the word on the button** · `web/src/invoices/Form.tsx` · 4 min · `step:word`

· Then review

◆ **You** approve the change before opening the pull request

Stays the same: what the button does, and every other form. No choices were made for you. No risks found.

## 1. Change the word on the button · `step:word`

Changes the text of the button. What it does stays the same.

builder · Opus 5.6 · 4 min · waits for nothing

- **Undo**: Can be undone
- **Where it may write**: `web/src/invoices/Form.tsx`, `web/src/invoices/Form.test.tsx`

### Changes `web/src/invoices/Form.tsx` · `step:word:web/src/invoices/Form.tsx`

**web/src/invoices/Form.tsx**

```typescript
<Button type="submit">
  Send invoice
</Button>
```

### Changes `web/src/invoices/Form.test.tsx` · `step:word:web/src/invoices/Form.test.tsx`

The test of this step

**web/src/invoices/Form.test.tsx**

```typescript
expect(button).toHaveTextContent("Send invoice")
```

### Its proof · `proof:word`

1. The button reads “Send invoice” · `npx vitest run Form`

## What it touches

|  | File |  |
| :--- | :--- | :--- |
| changes | `web/src/invoices/Form.tsx` | Changes the text of the button. What it does stays the same. · step 1 |
| changes | `web/src/invoices/Form.test.tsx` | The test of this step · step 1 |

|  | Outside |  |
| :--- | :--- | :--- |
| changes | The invoice form | one button says something else · step 1 |

## About $0.15

Estimated by the planner.

## Where this plan comes from

**Read**

- `web/src/invoices/Form.tsx`
- `web/src/invoices/Form.test.tsx`

Planned by planner · Opus 5.6 · in 1 min 12 s