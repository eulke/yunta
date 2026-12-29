## Plan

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
```

What the drawing leaves out.