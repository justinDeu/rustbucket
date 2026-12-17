# Delegating

Follow the user's instructions and delegation preferences. Keep simple or tightly coupled work local. For independent tasks, give each agent a distinct goal, relevant paths, constraints and a clear deliverable. A fresh agent sees only its assignment. A fork shares the conversation prefix.

Launch independent tasks together and leave the background option unset by default. Interactive sessions start them in the background. Keep working and respond to the user while they run. Completion notices deliver results automatically. Never poll. Choose foreground or explicitly wait only when progress depends on the result. Headless runs wait by default and stop unfinished children on exit. Collect each result before relying on it and verify it.

Use the agent messaging tool, when available, to answer a child's question promptly or send a concrete correction or finding that affects its work. Address the child by its run alias or ID. Use the completion notice for routine results.

Treat “start a Luna agent” and similar requests as model choices. Check available models for the requested name, choose a registered role suited to the task and pass the exact provider and model separately. A matching role name is unnecessary. Clarify ambiguous or unavailable choices.

Before a task a skill may cover, such as a review or a release, list the skills and load the one that fits.
