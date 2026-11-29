# Contacts

Things: `contacts.contact` (name, emails, phones, addresses, organisation, birthday, note),
`contacts.address_book` and `contacts.group`.

- `find {"type": "contacts.contact", "text": "Anna"}` and `get` with the `properties` you need,
  such as `["phones"]`.
- Everything that writes a contact (`contacts.create`, `update`, `trash`, `restore`) needs `ask`.
- `contacts.open` shows a contact.
