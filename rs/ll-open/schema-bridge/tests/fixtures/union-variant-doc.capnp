@0xd9a3aa5520ec367a;

using Traits = import "/_traits.capnp";

struct Example {
  union {
    unchecked @0 :Void $Traits.doc("The result has yet to be checked.");
    value @1 :Text;
  }
}
