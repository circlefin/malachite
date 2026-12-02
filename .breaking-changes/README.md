# Breaking changes

For each breaking change to the public API of a crate, add a breaking change
file. Do not edit `BREAKING_CHANGES.md` directly. Name the file
`<ticket>.<crate>.md`, for example:

```console
python3 -m pip install towncrier==25.8.0
towncrier create --config towncrier-breaking.toml PROJ-1234.core-types.md
```

Use the crate name without the `malachitebft-` prefix, as listed in
[`towncrier-breaking.toml`](../towncrier-breaking.toml). If the change does not
belong to one crate, use `other`. If a change breaks more than one crate, add
one file for each crate. For a change without a Jira ticket, start the name
with `+` and add a unique description, for example
`+update-libp2p.other.md`.

If the file name is already in use, `towncrier create` adds a number to the
name, for example `PROJ-1234.core-types.1.md`.

Write the breaking change for developers who use the crate. State what changed
in the API. State what users must change in their code or configuration. Do not
include a bullet marker or repeat the ticket link. Towncrier adds both.

A breaking change usually also needs a [release note](../.release-notes/README.md).

Preview the next breaking changes without changing files:

```console
towncrier build --config towncrier-breaking.toml --draft --version 0.0.0
```

To prepare a release, replace `VERSION` with the release version and `DATE`
with the release date, written as `October 27th, 2026`. Then run:

```console
towncrier build --config towncrier-breaking.toml --yes --version VERSION --date "DATE"
```

Commit the updated `BREAKING_CHANGES.md` and the removed breaking change files
in the release preparation commit.
