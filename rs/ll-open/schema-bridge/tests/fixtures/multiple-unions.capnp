@0xc9bd2ccee845eed6;

struct Example {
  union {
    pass @0 :Void;
    fail @1 :Text;
  }
  scope :union {
    local @2 :Void;
    remote @3 :Text;
  }
}
