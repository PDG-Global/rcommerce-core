# Release signing keys

Release binaries are published on the
[releases page](https://github.com/PDG-Global/rcommerce-core/releases) as
`<name>-<target>` files plus a `SHA256SUMS.txt` and its signature
`SHA256SUMS.txt.minisig` ([minisign](https://jedisct1.github.io/minisign/)).

## rCommerce release signing key (minisign)

```
RWRkl3sMMAtV5HNqMDuSu10aXflxWmm91aHpLMvsqWPIQKHtTbqZeoDt
```

First used for the v0.2.4 release (key ceremony 2026-12-15). Releases before
v0.2.4 ship `SHA256SUMS.txt` without a `.minisig`.

## Verify a download

```sh
# 1. The checksum list is genuine (signed by the key above)
minisign -Vm SHA256SUMS.txt -P RWRkl3sMMAtV5HNqMDuSu10aXflxWmm91aHpLMvsqWPIQKHtTbqZeoDt

# 2. The files you downloaded match the signed list
shasum -a 256 -c SHA256SUMS.txt --ignore-missing
```

`--ignore-missing` skips binaries for platforms you did not download; every
file you did download must print `OK`. A file that fails either step must not
be run.
