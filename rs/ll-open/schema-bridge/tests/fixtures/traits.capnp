@0xe92f0b5d47c8a613;

using Traits = import "/_traits.capnp";

# One field per field trait, and `plain` with none.
struct Traited $Traits.doc("DocText") $Traits.op((name = "traited")) {
  plain     @0 :Text;
  documented @1 :Text $Traits.doc("DocText");
  omittable @2 :Text $Traits.optional;
  defaulted @3 :Text $Traits.default("\"set\"");
  mapped    @4 :List(Entry) $Traits.map;
  placed    @5 :Text $Traits.position(0);
  named     @6 :Text $Traits.valueName("file");
}

struct Entry { key @0 :Text; value @1 :Bool; }

enum Level $Traits.doc("DocText") {
  low @0 $Traits.doc("EnumerantText");
}
