// Synthetic samples: the structure of the real pages, with invented text.
export const serverIndex = `# Index

- [10.44 Release Notes: Dec 04, 2026 - Dec 09, 2026](https://docs.snowflake.com/en/release-notes/2026/10_44.md)
- [10.2 Release Notes (with behavior changes): Jan 26, 2026-Jan 30, 2026](https://docs.snowflake.com/en/release-notes/2026/10_2.md)
- [January 15-17, 2024 — 8.2 Release Notes](https://docs.snowflake.com/en/release-notes/2024/8_02.md)
- [Jan 2, 2026: Something else](https://docs.snowflake.com/en/release-notes/2026/other/2026-01-02-thing.md)
`;

const row = (cells: string[]) => `    <tr>\n${cells.map((c) => `      <td>${c}</td>`).join('\n')}\n    </tr>`;
const table = (...rows: string[]) => `<div>\n  <thead>\n    <tr>\n      <th>Bundle</th>\n    </tr>\n  </thead>\n  <tbody>\n${rows.join('\n')}\n  </tbody>\n</div>`;

export const bundlesPage = `# Announcements

## Upcoming pending changes

${table(
  row(['**2027_01**', 'Not started yet.', '', '']),
  row(['**2026_08**', '\n\nIntroduced in the 10.37 release (October 8-16, 2026) as **Off**.\n\n', '[2026_08 Bundle](/release-notes/bcr-bundles/2026_08_bundle)', '']),
)}

## Recently implemented changes

${table(row(['**2026_07**', 'Introduced in the 10.32 release (September 5-9, 2026).\n\nChanged in the 10.37 release (October 8-16, 2026).', '[2026_07 Bundle](/release-notes/bcr-bundles/2026_07_bundle)', '']))}
`;

export const unbundledPage = `# Unbundled

## Recently implemented changes

${table(row(['**December 9, 2026**', 'Widgets', '[Widgets: the \`frob\` column [beta] is renamed](/release-notes/bcr-bundles/un-bundled/bcr-9001)', 'See [other](/sql-reference/x).']))}

## Upcoming pending changes

${table(
  row(['**TBD**', 'Gadgets', '[Gadgets get a knob (Pending)](/release-notes/bcr-bundles/un-bundled/bcr-made-up-slug)', '']),
  row(['**January 18, 2027**', 'Gizmos', '[Gizmos default to on](/release-notes/bcr-bundles/un-bundled/bcr-9002)', 'None']),
  row(['**Soon**', 'Nothing linked yet', 'Unannounced', '']),
)}
`;
