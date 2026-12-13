# Localisation

Code is written in US English, the development language (`[workspace.metadata.l10n]` in
`Cargo.toml`), and the English text is the key:

- `tr!("Open File…")`, `tr!("{app} quit unexpectedly", app = name)`;
- `tr!(context = "key", "Delete")` when one English text has two meanings (gettext's msgctxt);
- `trn!("{count} file", "{count} files", count = n)`: the first argument picks the plural form;
- `text!("Copy")` makes a `Text` kept for later and translated with `.tr()` (gettext's `N_`).

The macros check at compile time that every `{placeholder}` has an argument. Keys are always
literals, never built at run time. The English writes “can’t”, never “cannot”, with the
typographic apostrophe.

**Catalogs.** Every language, English included, is a gettext `.mo` file per program,
`/usr/share/bande/l10n/<program>/<lang>.mo`, holding every string of every crate linked into
that executable. `bande-l10n-tool pack` writes them: `en.mo` from the code's keys (marked
`X-Bande-Development: yes`), shipped in the program's own package, and one tree per other language
for the language packs ([packaging.md](packaging.md)). Translators edit `crates/**/locales/<lang>.po`;
a regional file lists only what differs from its language: `en-GB.po` holds British English, the spelling (Colour, Centre, Minimise) and the words (Bin for Trash).

**Lookup** (`bande-l10n`). A program reads its folder once, on its first string, and takes the
first language in `LANGUAGE`, `LC_ALL`, `LC_MESSAGES`, `LANG` that has a catalog there (`pt-BR`,
then `pt`), else the development catalog. A string is looked up in that catalog, its language
without the region, the development catalog, and finally shown as the English in the code. `Program::named` opens another program's catalogs the same way,
for text it declares in a file, such as the titles in an [intents](intents.md#manifest) manifest. A
catalog is read into memory and searched in place; fallbacks are opened only on a miss. Since the
key is the English, a translation is only ever used for the English it was made for. A language
change applies at the next start of each program.

**Dates and times** (`bande-datetime`). `DateFormats::from_env` formats for the first locale in
`LC_ALL`, `LC_TIME`, `LANG`, with the Time format chosen in Settings ▸ Language & Time
(`clock-format`: `automatic`, `24-hour` or `12-hour`), read once per program from
`org.bande.Config` without starting it. The taskbar clock, the lock screen and Settings follow a
change at once; other programs at their next start. The login screen, which has no user yet, uses
`DateFormats::for_language`, the locale's own clock.

**Checks.** `bande-l10n-tool check ci/l10n-complete` (in `ci/release/lint.sh`) fails on a broken
`.po`, an entry the code no longer has, a placeholder the English lacks, a wrong number of plural
forms, two crates of one program translating the same English differently, a language in
`ci/l10n-complete` with a gap, a program package without its English catalog, and a `.po` that
differs from what `update` would write.
`bande-l10n-tool update` adds new English to each `.po` in the order the code uses it and drops
what the code no longer has.
