@0xc58d1e60b7a2f394;

using Traits = import "/_traits.capnp";

struct Lookup $Traits.doc("Look one thing up.")
    $Traits.op((name = "lookup", output = "Found")) {
  key @0 :Text;
}

struct Found $Traits.doc("What was found.") {
  color @0 :Color;
  parts @1 :List(Part);
  union {
    owner @2 :Owner;
    none  @3 :Void;
  }
}

enum Color { red @0; blue @1; }
struct Part { within @0 :List(Part); name @1 :Text; }
struct Owner { name @0 :Text; mark @1 :Void; }

# Nothing Found reaches.
enum Unused { one @0; }
struct Elsewhere { found @0 :Found; }

struct Ping $Traits.doc("Declare no reply.") $Traits.op((name = "ping")) {
  key @0 :Text;
}
