@0x9d464a6c5df4be73;

using Traits = import "/_traits.capnp";

struct Plan $Traits.doc("Plan a bundle.") $Traits.op((name = "runtime_plan", tags = ["standalone"])) {
  bundle @0 :Text $Traits.position(0);
  config @1 :Text $Traits.optional $Traits.valueName("file");
}
