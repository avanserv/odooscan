# Suppressing a finding

Write `odooscan: ignore[OD103]` in a comment, or `noqa: OD103`. A trailing comment covers its own
line, and a comment alone on a line covers the next one. When two comments cover one line, on their
own lines or side by side, both count. `odooscan: ignore` without codes covers every rule but
[OD001](rules/OD001.md). XML takes the same text inside `<!-- -->`, and JS after `//`, or inside
`/* */` for its own line. In a `.po` or `.pot` file, write `# odooscan: ignore[OD801]` anywhere
among the comments of the entry the finding is on.

A reason may follow the codes: `# odooscan: ignore[OD103] each batch stands alone`. Set
[`require-reason`](configuration.md#reasons) to have every comment give one.

[OD001](rules/OD001.md) reports a code that suppresses nothing, so that a comment goes when its
finding does.
