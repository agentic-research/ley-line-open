Section: Changed

- **`leyline rootfs import-oci --from-registry` reads an image name as Docker
  does** (bead `ley-line-open-97b636`, cloister's ask 17). A first component
  with an uppercase letter is a registry (`Registry/app@sha256:…`), and a
  bracketed IPv6 address needs no port (`[::1]/app@sha256:…`). A host Docker
  refuses is refused here too, before any request: one with an empty component
  or a `-` at the end of one (`host..io`, `-host.io`), or a port above 65535.
