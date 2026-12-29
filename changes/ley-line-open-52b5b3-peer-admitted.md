Section: Fixed

- **A guest's first connection is no longer refused when it comes early** (bead
  `ley-line-open-52b5b3`, ADR-0046 S5). The supervisor named the worker to its
  connection broker and went on without knowing that the broker had read the
  name; a connection made in between was refused as a stranger's. The broker now
  answers when it admits the worker, and the run goes on after that. A broker
  that refuses the name, or is gone, fails the start with its reason.
