# Flaggo manifesto

## AI and software

**AI writes code.** A developer asks a model to implement a queue worker.

**AI calls code.** An agent calls a tool to submit a job to the queue.

**Code calls AI.** The worker asks a model to classify each incoming job.

The worker also needs to decide how many jobs to run at once. Could it
learn from past runs without asking a model every time it needs a limit?

That's where Flaggo fits: **AI improves the policies that code evaluates.**

## From configuration to closed-loop learning

Start with a fixed limit. The examples below are TypeScript pseudocode.

```typescript
const concurrency = 16;
```

When the queue starts growing, the team wants to try 32. With the limit
in code, that takes a new deployment. **Remote configuration** lets the
team change the value while the worker runs.

```typescript
const concurrency = remoteConfig.get("concurrency");
```

But 32 might help one worker drain its queue and cause another to overwhelm
a struggling downstream service. With **feature management**, the team can
write targeting rules that select different values for different conditions.

```typescript
const concurrency = flags.getNumberValue("concurrency", 16, context);
```

The team can run an experiment comparing 16 and 32, then analyze the
results offline. Under similar loads, which limit helped more jobs finish
on time without increasing downstream errors?

That's already a feedback loop. Engineers and data scientists use the
results to refine targeting rules and decide what to test next. Some
feature management platforms automate parts of this work.

**What if software could propose a better rule from those results?**

There are two ways AI could help. The worker could ask a **runtime model**
to choose a limit each time it needs one.

```typescript
const concurrency = await model.predict(context);
```

With **Flaggo**, AI analyzes outcomes in the background and proposes rules
for future decisions. The worker gets its answer from the active policy.

```typescript
const concurrency = await flaggo.decide("concurrency", context);
```

From the worker's perspective, this looks much like evaluating a feature
flag. The difference is how the policy evolves.

## Closing the feedback loop

The developer defines the **decision**: how many jobs may run at once?
The allowed range is 1 to 32, with a default of 16. The worker supplies
two facts as **evaluation context**: whether the queue is growing and
whether the downstream service has spare capacity.

The initial **policy** always returns 16. The team's **objective** is to
finish more jobs on time without increasing downstream errors.

Looking at the team's experiment, Flaggo might find that 32 helped
only when the downstream service had room for more requests. It can
propose a more selective policy:

> Run up to 32 jobs when the queue is growing and the downstream service
> has spare capacity. Otherwise, run up to 16.

Flaggo validates the proposal. Accepting it does not change what workers
receive. Only authorized activation puts the policy into use. The worker
enforces its own safety limits and reports what it did and how the jobs
turned out. Those observations inform the next proposal.

## What counts as learning?

A record that Flaggo returned 32 does not tell us whether the worker
started 32 jobs. A drop in queue depth might mean fewer jobs arrived.
Learning means checking what the application did, comparing outcomes,
and recording what remains uncertain. Sometimes the right recommendation
is to keep 16.

## Why not call a model at runtime?

Classifying a job might require interpreting a description nobody has seen
before. A model can be valuable right there, while the worker is waiting
for an answer. Choosing a concurrency limit from two known conditions is
different. Once we have a good rule, we can evaluate it directly.

| | Runtime model | Flaggo |
| --- | --- | --- |
| What does AI produce? | A value for this request | A proposed policy for future requests |
| When does inference happen? | During evaluation | In the background, between evaluations |
| What determines the answer? | The model's prediction | The active policy and complete inputs |

With Flaggo, the same policy and complete inputs always produce the same
value. The worker never waits for AI to investigate yesterday's results.

## Why Flaggo

**Software should be able to learn from experience without sacrificing
the predictability of code.**

**Developers define decisions. Policies select values. Flaggo learns from
outcomes to propose better policies.**

See the [product vocabulary](VOCABULARY.md) for the terms behind this
example and the [design principles](design/README.md#design-principles)
for how they guide the system. The [application-level learning design](design/architecture/APPLICATION_ANALYSIS.md)
distinguishes this direction from the current implementation.
