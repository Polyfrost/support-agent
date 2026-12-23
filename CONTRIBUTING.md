# Contributing

## Pull Requests
To contribute to Polyfrost's support agent, please open a pull request. Here are the basic guidelines.

Guidelines for pull requests:
- **Clear description**: Make sure you document **what** was changed and **why** the change was needed.
- **One pull request per feature**: Please open an individual pull request for each new feature or for each bug fix, this makes it easier for us to keep track of everything.
- **Update documentation**: Please update the documentation of features your pull request effects, and if you don't have access to this docmentation please state it in your pull request description.

Please note that this is an internal tool and we do not accept unsolicited feature PRs.

## Formatting

Before opening a PR, make sure to run `cargo fmt` and `cargo clippy --fix`.

## Commit messages

Commits follow [Conventional Commits 1.0.0](https://www.conventionalcommits.org/en/v1.0.0/):

```
<type>(<scope>): <description>
```

- `type` is one of `feat`, `fix`, `refactor`, `perf`, `docs`, `test`, `style`, `build`, `ci`, `chore` or `revert`.
- `scope` is optional. Use the module or area the change touches, or `deps` for dependency bumps.
- Write the description in the imperative, starting lowercase, with no full stop at the end.
- Mark a breaking change with `!` before the colon.
- Keep the subject under about 72 characters. Only add a body to reference an issue, such as `Fixes #12`.
- Put one change in each commit. Unrelated fixes go in separate commits.

Examples:

```
fix(spark): accept Client thread for 1.8.9
chore(deps): bump reqwest to 0.13.1
feat!: rename the config file
```
