@0xd07b94e3a6f1c825;

using Traits = import "/_traits.capnp";

struct Lookup $Traits.doc("Look one thing up.")
    $Traits.op((name = "lookup", output = "Missing")) {
  key @0 :Text;
}
