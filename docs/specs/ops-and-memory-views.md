# Ops panel and Memory panel

**Planned, no code yet:** both panels.

**What exists instead:**

| Wanted | Today |
|---|---|
| Providers: state, key, address | Settings → Providers & subscriptions, API keys & search; `mlc providers ls` |
| Models: window, abilities, price | Settings → Models; `mlc models --detail` |
| Usage and costs | Settings → Usage, `mlc usage`: windows of subscriptions, dollars and a cap per agent on API keys (`usage.md`) |
| Souls | one text per agent (`mlc agent spawn --soul`, `mlc agent set --soul`); no record with a name, versions or an author |
| Memory | `mlc memory` and the agents' tools (`memory-retrieval.md`) |

There is no log of every model call, no table of prices the owner can edit, and no cost per room, soul or schedule.

## 1. Ops panel

* **One row per model call**, written once by mlcd: time, provider, model, agent, room, tokens in, out and cached, duration, schedule if any. Everything
  shown is added up from these rows; the sums are kept until a new row arrives.
* **Cost** = rows times a table of prices the owner can edit. A model without a price shows "unknown", never $0. After a change of the table, old costs say
  "at today's prices". A subscription shows tokens and windows, never a dollar figure.
* **Views:** by hour, day and week; by model, provider, agent, room and schedule. The parts add up to the whole.
* **Limits** per agent, room and in all, per day and month. At a limit: warn, and stop the agent or the provider, as the owner chose. The cap per
  agent of today is one of them.
* **Souls** as records: name, text, usual model, tags, who changed what and when. An agent has one. One that is in use cannot be deleted.
* No key is ever shown, only that there is one.

## 2. Memory panel

* **Search** on top. It calls the same function as `memory_search`, so a person sees exactly what an agent would see, with the hint to narrow the query. A
  switch shows the parts of each score.
* **Graph** on the left: records and their links. Colour says the kind, a mark says stale, size the number of links. Filters: kind, tag, agent or
  person, stale. What a running agent has read is marked (`MemorySeen` exists for that). Many records are drawn as groups.
* **One record** on the right, read with `memory_get` only when it is clicked: text, where it comes from, pinned files and their version now, links, who read
  it. Changing a decision or a rule goes through the review.
* **A list of stale records** with one click to review each. This is the most useful part: an old record misleads an agent without anybody
  noticing.

It would be a widget of its own (`widgets.md`), in a crate beside `nav` and `chat`.

## 3. Tests to write with it

The panel's search answers the same as an agent's; sums equal the rows; a call is counted once; a missing price is never $0; a limit stops what it should;
no key in any view; the stale list holds exactly the stale records; a graph with thousands of records draws groups.
