# Processes

Things: `processes.process` (name, app, processor, memory, disk, network, started).

- `processes.compute_load` gives how much of the processor, memory, disk and network is used now.
- `find {"type": "processes.process", "filters": {"order": "processor"}}` gives the busiest first;
  `get` tells more of one.
- `processes.stop` ends a `process` and may lose its work: it always needs `ask`.
