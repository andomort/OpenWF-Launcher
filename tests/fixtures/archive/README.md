# Archive fixture provenance

`versions_2026-12-21.html` is the unmodified HTTP response body from:

- Source: `https://about.openwf.io/versions`
- Retrieved: 2026-12-21
- Size: 157,478 bytes
- SHA-256: `45232C90FA564540A8CC860E942350381570B42C9A71155F17EF78E9E2D1A655`
- Parsed inventory: 232 rows, comprising 129 Steam releases, 57 update patches, 45 user installations, and 1 Café release.

The fixture exists so catalog parsing and normalization tests are deterministic and make no network request. It is public version metadata, not Warframe game content. When the upstream schema changes, add a new dated fixture instead of overwriting this evidence. Tests may then declare both the historical contract and the new shape.
