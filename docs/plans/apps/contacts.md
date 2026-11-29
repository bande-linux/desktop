# Contacts and shared accounts

Domain: [contacts](../../architecture/intents/domains/contacts.md),
[accounts](../../architecture/intents/domains/accounts.md). Package A1b. Size L.

**There is.** vCard 2.1 to 4.0, CardDAV with offline sync, the Contacts app with
groups, import, export, merge and undo, its [domain](../../architecture/intents/domains/contacts.md),
completion in Mail and Calendar, keyring sharing between
named programs, tests. On branch `accounts-wip`: one accounts store and a Settings pane.

**Work.**
1. A1b: the accounts store written again on `main`'s setup guide; Mail, Notes, Calendar and Contacts
   read it.
2. Whether others can read a mailbox: D2, IMAP `NAMESPACE` and ACL in `bande-mail-core`.

**Done when** one account set up once serves mail, notes, calendar, contacts and tasks, and "email
mom" finds her.
