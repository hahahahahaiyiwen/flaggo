# Flaggo manifesto

## AI and software

At development time, **AI writes code**. It helps developers turn an idea
into an implementation faster. But AI-generated code is still subject to the
software development and deployment cycle.

At runtime, **AI calls code**. An agent can choose a tool, call it to
perform a task, and use the result to decide what to do next.

And increasingly, **code calls AI**. An application can ask a model to
classify a support ticket or predict which orders need review.

Smaller, faster models make it practical to call AI more often at runtime.
Specialized models like [Jev](https://docs.typesafe.ai/concepts/system-one)
also give applications a more predictable response format: typed answers
and probabilities instead of free-form text.

Consider a worker that processes jobs from a queue. To decide how many
jobs to run at once, it could ask a model at runtime:

```typescript
const concurrency = await model.predict(context);
```

Here, every read becomes a model inference. Specialized models may be a
good fit for some use cases, but not all.

**So, what are the alternatives?**

## From code to configuration

Start with a limit written directly into the application:

```typescript
const concurrency = 16;
```

To change the limit, a developer edits the code and redeploys the worker.

Move the value into local configuration:

```typescript
const concurrency = config.get("concurrency");
```

Now the same code can run with different limits. If the worker reads its
configuration only at startup, changing the value still requires a restart.

Move it into remote configuration that the worker refreshes while it runs:

```typescript
const concurrency = remoteConfig.get("concurrency");
```

The team can now change the limit independently of the worker's release
cycle. No code change, restart, or application deployment is required.

That separation is the starting point for Flaggo. Once a team can change
the value at any time, **how does it know when to change it, and what to
change it to?**

## How configuration decisions are made today

Configuration decisions often follow a **data-driven feedback loop**.
Teams use telemetry to decide what to change, then measure the outcome
to guide their next decision.

For example, when the queue grows, the team might raise the concurrency
limit, then check whether more jobs finish successfully without an
increase in downstream errors.

## Closing the loop

With Flaggo, developers define the goal and the limits. For the worker,
the goal is to finish more jobs per minute without exceeding the downstream
error budget.

AI analyzes past decisions and their outcomes in the background. Instead
of suggesting a new fixed limit, it might propose a rule: raise the limit
from 16 to 32 only when the queue is growing and the downstream service
has capacity.

```yaml
rules:
  - name: increase-concurrency
    when:
      expression: attributes.queue_growing && attributes.downstream_has_capacity
    return:
      value: 32
```

Once the rule is validated and activated, the worker can use it without
a redeploy. In TypeScript pseudocode:

```typescript
const concurrency = await flaggo.decide("concurrency", context);
```

Flaggo evaluates the rule without calling a model. The same rule and
inputs always yield the same limit. The worker decides whether to apply
it and reports the outcome, giving AI new evidence for the next proposal.

## Why Flaggo

**Software should be able to learn from experience without sacrificing
the predictability of code.**

We want developers to spend less time tuning individual values and more
time defining what success looks like and which limits must hold.

With Flaggo, AI helps improve the rules between decisions. Code evaluates
them at runtime.
