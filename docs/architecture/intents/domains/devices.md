# Devices

Part of [Bande Intents](../../intents.md). Main noun `device`; also `print` (`job`) and `scanners`
(`scanner`). Owner: `bande-system-intents`. Work package D13.

| Thing | Properties (* foreign, ~ name) | In `find` |
| :--- | :--- | :--- |
| `devices.device` | name~ text, kind `sound` `input` `phone` `other`, connected, known bool, battery integer | all |
| `print.printer` | name~ text, state `ready` `printing` `stopped`, reasons, paper list<text>, default bool | name, state, reasons, default |
| `print.job` | title\* text, state `waiting` `printing` `stopped` | all |
| `scanners.scanner` | name~ text | all |

| Intent | Parameters | Effects | Undo | Code | P |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `devices.find` | `text`, `kind`, `nearby` | `read`; with `nearby` `disrupt` |  | done | A |
| `devices.get` | `devices`, `properties` | `read` |  | done | A |
| `print.find_printer` | `text`, `nearby` (then prepared, as `disrupt`) | `read` |  | done | A |
| `print.find_job` | `printer` | `read`; foreign for the titles |  | done | A |
| `print.get_printer` | `printers`, `properties` | `read` |  | done | A |
| `scanners.find` | `text` | `read` |  | ready | B |
| `devices.connect`, `devices.disconnect` | `device` (a paired one) | sound `change`, else `disrupt` | each other | done | A |
| `print.start` | `file`, `printer`, `copies`, `pages` (`text`, as `1-3,7`), `sides` (`one`, `two`), `paper`, `colour` (`bool`) | `send` |  | done | A |
| `print.cancel_job` | `job` | `disrupt` |  | done | A |
| `devices.add` | `device`; not a keyboard or pointer, and the owner confirms the code | `critical` | `devices.remove` | ready | B |
| `print.add_printer`, `print.remove_printer` | `address` (`uri`: `ipp`, `ipps`); `printer` | `critical` | each other | ready | B |
| `scanners.create` | `scanner`, `pages`, `colour`, `format`, `within` | `disrupt` | `files.trash` | ready | B |
| `print.set_default` | `printer` | `change` | the earlier one | ready | B |
| `devices.remove` | `device` | `disrupt` |  | ready | C |
| `print.pause_printer`, `print.resume_printer` | `printer` | `disrupt` | each other | ready | C |

Phrases in Search: "connect {device}".

A device's token is a digest of its Bluetooth address, and a printer's a digest of the print
service's id of it. Without `nearby`, `devices.find` gives the devices BlueZ has paired or seen; with
it, Bluetooth first searches for ten seconds without making the computer visible, and
`print.find_printer` has the print service search the network for five. `paper` asks the printer,
so it is not in `find`. A printer the print service cannot reach is `stopped` with the reason
`offline-report`; a CUPS queue gives its own state and reasons. Jobs are the print service's and
the person's own in CUPS, and a job is within its printer. `print.start` prints a PDF file, on the
default printer when none is named; a printer that was only found nearby is searched for again for
five seconds. It gives the job, except on a CUPS queue, which takes the job over under its own
number: `print.find_job` finds it there.
