@0xe1f0c2a37b9d4e15;

using Traits = import "/_traits.capnp";

struct Copy $Traits.op((name = "copy")) {
  from @0 :Text $Traits.position(0);
  to @1 :Text $Traits.position(0);
}
