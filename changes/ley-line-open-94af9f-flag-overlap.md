Section: Fixed

- **`--persistent-state-root` refuses a root that overlaps the CAS, the run
  root or the source tree** (bead `ley-line-open-94af9f`). A guestState
  namespace beneath the root is mounted writable at a guest's `/data`, so a
  root equal to, inside or above the CAS root let a signed namespace name
  reach CAS objects, and one sharing the run root reached other runs'
  rootfs. The execution daemon now refuses such a root at start, along with
  one that is missing or writable by another user, with the rules the
  deployment-config host check applies. The backend and the connection
  broker are given the root together.
