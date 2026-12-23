# Security

## Reporting a problem

Please report security problems privately, not in a public issue:
open the repository's **Security** tab on GitHub and choose
**Report a vulnerability**.

Include the torlnk version (`torlnk --version`), your system, and the
steps that show the problem. You should get an answer within a week.

Only the latest release gets fixes.

## What torlnk treats as untrusted

- Everything a search site, tracker or peer sends.
- Torrent metadata: names, file paths and tracker lists.
- Release files, until their checksum matches.

A way for any of these to run code, write outside the download folder,
or reveal an address that the proxy setting should hide is a security
problem.
