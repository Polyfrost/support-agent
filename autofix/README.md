# Autofix

Takes a bug the support bot filed and turns it into a pull request that a person can merge. It never merges, releases or sends anyone a jar, and it never touches feature requests.

One run handles one issue:

1. **Pick.** Open issues by `polyfrost-bot-bot` with `bug` and `support`, in the repos listed in `autofix.py`. It skips issues that are assigned, labelled `reviewing` or as a feature, or already have a pull request. Crashes go first. It adds `reviewing` so nobody works on the same bug.
2. **Fix.** The model finds the cause and stops if it's a feature, not ours or not proven. Otherwise it writes the fix, which has to compile on every version and goes through the repo's own `polyCheck`. A fresh model session judges the approach against [`rules.md`](rules.md), and a different model reviews the code for up to three rounds.
3. **Publish.** Opens a draft from `autofix/issue-<n>`. It becomes ready for review once the repo's own checks pass. If they fail it stays a draft, and the run fails with links to them.

When it stops, the issue gets `autofix-skipped` and the reason is in the run's summary. Remove the label to let it try again, or start a run for that issue with a note.

The model can only read and edit files in a checkout. Builds run in a container without any keys, and the job that can push never runs the model or the repo's code. Changes to workflows, build files, scripts, the Gradle wrapper, binaries and translations are refused.

## Repos it leaves alone

The list covers about 40% of the open bot issues. The rest needs a person or another tool:

- DataStorageV2: the issue is about a bundled mod, and the cause is mostly in that mod's repo.
- OneLauncher: not a Gradle build, so the sandbox can't build a fix.
- Keyframe: has no checks that would test the fix.
- Polydium-Legacy: its open issues are mostly Vulkan speed and glitches on certain graphics cards, which the code alone can't prove. They also lack the `support` label.
- ForgeCompat: its bugs depend on other people's jars, which the sandbox doesn't have.

## Setup

Until all four are set, a run ends early with a notice. Put them in an environment named `autofix` in this repo's settings, and limit that environment to the `main` branch.

| Name | Kind | What it is |
|---|---|---|
| `AUTOFIX_CPA_URL` | secret | CLIProxyAPI's base URL |
| `AUTOFIX_CPA_KEY` | secret | A CLIProxyAPI client key made for autofix only, so it can be revoked on its own |
| `AUTOFIX_APP_ID` | variable | The GitHub App's id |
| `AUTOFIX_APP_KEY` | secret | The GitHub App's private key |

The App needs Contents, Issues and Pull requests set to read and write, and has to be installed on the repos in the list. `AUTOFIX_MODEL` and `AUTOFIX_REVIEW_MODEL` are optional variables that change the models.

Try one issue first: Actions, Autofix, Run workflow, with a repo and an issue number. The schedule stays off until the repo variable `AUTOFIX_ENABLED` is `true`. It then takes one issue every three hours, and leaves a repo alone while it has two open autofix pull requests.
