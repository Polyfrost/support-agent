# Autofix rules

Every step gets this file: finding the cause, writing the fix, the approach gate and the review.

## Stop without a pull request

- The issue asks for something new: a feature, a setting, a different default, a design change, or support for another mod or client. Only bugs get fixed here. If it is unclear whether it is a bug or a wish, treat it as a wish.
- The cause is in another repo, a third-party mod, the driver, the server or the player's setup. Name the owner. Don't work around it here.
- The cause isn't proven. Proof is a log line, a stack trace, profile data, or code that can be followed from input to wrong result. "Likely" isn't proof. The issue's "Likely problem areas" section is a guess.
- The behaviour looks deliberate: a comment, a test, a setting or a commit in the history explains it. Constant offsets, version allow-lists and code that saves and restores state are usually there for a reason, so find it first.
- An open pull request or a recent commit is about to remove or rewrite the code with the bug.
- The code on the default branch already fixes it, or an open pull request does.
- A closed pull request tried the same idea and was turned down. Read why in the history.
- The fix needs a game client, special hardware or a benchmark to know if it's right, and the code alone can't show it.

Stopping is a good result. A wrong pull request costs more than no pull request.

## Reject the fix if it

- hides the symptom: turns a feature off or down, flips a default, adds a cap, timeout, retry or null check around a wrong state, or switches itself off when some mod is present;
- puts the fix behind a new or off-by-default setting, so a normal player still has the bug;
- changes JVM, launcher, GC or JIT flags for every player to hide one mod's problem;
- lands in another repo or layer than the cause. When two or more of our mods have the bug, the fix belongs in the library they share;
- adds risk for all players to fix one player's case. Name each group whose behaviour changes;
- fixes only some of the places with the bug. Check every Minecraft version, loader and caller, or say why one can't have it;
- adds work to a frame path (render, HUD draw, layout) when the result only changes on a tick or an event;
- adds a model submit, draw or pass per entity, layer, item or particle;
- adds file IO, a scan or a network call to every launch, or a network call without a timeout and an offline fallback;
- deletes, moves or overwrites user files without a test that pins the exact paths;
- claims a speed-up without measured numbers, or costs FPS to fix something else;
- adds code where removing the code that causes the bug would do. Try deletion first;
- uses reflection or mixins into a partner's or third-party mod where an API or an upstream fix is the right way;
- adds compatibility for a third-party client or a cheat;
- uses a mixin with `require = 0` that fails without logging it;
- edits any language file except `en_us`, or only rewrites text;
- removes a comment that states a rule without saying why the rule no longer holds;
- repeats what vanilla, the loader or an installed library already does, or is far bigger than the job needs;
- needs special cases, timers or flags to make a simple action stick. Then the design is wrong.

## Write the fix

- Read `CONTRIBUTING.md` and `AGENTS.md` first, if the repo has them.
- Find every caller of what you change. Fix the shared cause once.
- One bug, one pull request, the smallest diff that fully fixes it. No drive-by cleanup.
- Never guess a Minecraft or loader API. Look it up in the sources you were given. If it isn't there, say so and stop.
- Add a small test when the logic can be tested without the game. Don't add test files to PolyPlus.
- If `src/` changes and the repo has a `CHANGELOG.md`, add one line for players under `[Unreleased]`, in the style of the lines around it. When players can't notice the change, put `Changelog skipped: <reason>` on its own line in the pull request text instead.
- Import names instead of writing fully qualified ones. Comment only what the code can't show.
- Leave build scripts, workflows and the Gradle wrapper alone.

## Write the pull request text

- Title: short, imperative, with the repo's usual prefix such as `fix:`.
- Body: two to five short lines in plain words. What breaks, for whom, the cause and its proof, then what the fix does. Name the one choice a reviewer would question.
- No headers, no lists of files, no bold labels, no closing line. Don't mention tools, models, builds or tests that you ran.
- Never include player names, ticket numbers or quotes from players.
