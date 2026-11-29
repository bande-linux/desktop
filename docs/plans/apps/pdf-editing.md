# PDF editing in Viewer

Domain: [documents](../../architecture/intents/domains/documents.md). Package A7, after D1c. Size
L.

**There is.** Reading and drawing in a confined process, page text and outline, creating PDFs.
In a confined editor, as an incremental update: rotate, move, remove and insert pages from the
Tools menu, with Undo; a page saved as a new document; `documents.create_from_pages` for split and
merge, which copies only the pages it keeps; text, check, radio and choice fields filled with an
appearance through `documents.update_form`. Signatures and certification are shown in Properties,
and a change of pages in a signed document says so first.

**Work.** Filling in forms in the window; notes, highlight, ink, with the screenshot tool's markup;
text copied from pictures too; text recognised from scans when a recogniser is installed;
`documents.create_export`; `fields` for `documents.get`; fields whose font has no Latin encoding;
editing an encrypted PDF.

**Done when** files from five producers survive every edit in three other readers, and a hostile
file reaches nothing.
