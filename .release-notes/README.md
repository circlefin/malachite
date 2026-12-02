# Release notes

For each user-visible change, add a release note file. Do not edit
`RELEASE_NOTES.md` directly. Name the file `<ticket>.<component>.md`, for example:

```console
python3 -m pip install towncrier==25.8.0
towncrier create PROJ-1234.engine.md
```

Changes to CI or documentation only, and refactors that do not change
behavior, do not need a release note.

Use one of the component names in [`towncrier.toml`](../towncrier.toml). If no
component applies, use `other`. If a change is visible to users of more than
one component, add one file for each component. For a change without a Jira
ticket, start the name with `+` and add a unique description, for example
`+document-release-process.other.md`.

If the file name is already in use, `towncrier create` adds a number to the
name, for example `PROJ-1234.engine.1.md`.

Write the release note for users of Malachite. State the behavior that changed.
State any action that users must take. Do not include a bullet marker or repeat
the ticket link. Towncrier adds both.

If the change breaks the public API, also add a
[breaking change](../.breaking-changes/README.md).

Preview the next release notes without changing files:

```console
towncrier build --draft --version 0.0.0
```

To prepare a release, replace `VERSION` with the release version and `DATE`
with the release date, written as `October 27th, 2026`. Then run:

```console
towncrier build --yes --version VERSION --date "DATE"
```

Commit the updated `RELEASE_NOTES.md` and the removed release note files in the
release preparation commit.
