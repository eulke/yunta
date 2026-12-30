## Plan

**The invoice button says what it does**

“Submit” does not tell people that the invoice leaves for the customer. Support explains it about twice a week.

`web/src/invoices/Form.tsx:88`

### One word changes, in one place

```
Submit  →  Send invoice
```

A test reads the button and fails today.

- **Time**: **about 4 min** (estimated)
- **Cost**: **about $0.15** (estimated)
- **Touches**: **1 screen** (and 1 file)
- **Undo**: **All of it** (until you ship)

### Steps

1. **Change the word on the button** · `web/src/invoices/Form.tsx` · 4 min

· Then review

◆ **You** approve the change before opening the pull request

Stays the same: what the button does, and every other form. No choices were made for you. No risks found.