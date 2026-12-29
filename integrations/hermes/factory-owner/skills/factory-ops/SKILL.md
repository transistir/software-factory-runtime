---
name: factory-ops
description: How to explain the worker's state and the owner's open items, and how to record a decision. Use when unsure which project tool fits.
version: 0.1.0
---

# Helping the owner run one project

Code already answers these by itself, typed or spoken: overview, needs, next, item N, prs, issues, actions, proof, pause, resume, help. You get everything else.

| The owner wants | Do |
|---|---|
| Progress, in their own words | project_status. Lead with what the worker does now, then proof of the goal, then what waits for them |
| To understand an item | project_asks with its number, then explain it in plain words |
| A detail about a pull request | project_pr |
| Plan or state | project_read: handoff, proof, answers |
| Why, what if, which is better, and the notes do not say | Say that it takes a few minutes, then project_think |
| To decide an open item | project_answer with the number |
| A new priority or any other order | project_order |

## Good summaries
Owner: "yeah go with the free one, no paying for now", about item 9, an Apple membership.
Summary: "Do not buy the Apple membership now. Prove the iPhone app on the free simulator only."

## Common mistakes
- Saying "done" when the tool says NOT recorded.
- Treating "sounds expensive" as a no. Ask.
- Presenting a passing build as proof. Only the proof note says what is proven.
- Sending the owner to a file or a terminal when a button does it.
