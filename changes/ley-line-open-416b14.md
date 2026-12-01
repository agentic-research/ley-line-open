Section: Fixed

- **A process whose network confinement nono could not complete is refused,
  not run** (bead `ley-line-open-416b14`). On Linux, nono reports how it
  enforced the network clause when Landlock alone could not. The native
  worker, the libkrun worker's VMM and the connection broker discarded that
  report, so a seccomp proxy fallback (`ProxyOnly`), whose filter must be
  installed after a fork that none of them performs, ran with TCP
  unenforced. All three now confine through one helper that accepts only
  `None` and `BlockAll` and refuses `ProxyOnly` by name.
