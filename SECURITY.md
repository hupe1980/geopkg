# Security policy

geopkg reads GeoPackage files and changesets that come from other programs and other people. On any input,
each of these is a bug; please report it privately:

- a panic, a hang, or unbounded memory;
- a file geopkg writes that SQLite's `PRAGMA integrity_check` rejects, or that loses or corrupts data on a crash;
- a file `validate()` calls conforming that breaks a requirement it checks, or a finding that is not true;
- a changeset applied, inverted or rebased to a different result than its definition, or a conflict passed over
  silently.

## Reporting

Please report vulnerabilities privately through
[GitHub security advisories](https://github.com/hupe1980/geopkg/security/advisories/new)
rather than a public issue.

## Supported versions

Until 1.0, only the latest release receives fixes.
