# zmq-iroh

Standalone Rust static library and C FFI header providing the Iroh QUIC transport adapter consumed by [Open-Transactions/libzmq](https://github.com/Open-Transactions/libzmq).

## Build and install

Requires a stable Rust toolchain, Cargo, and CMake 3.16+.

```sh
cmake -S . -B build -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/opt/zmq-iroh
cmake --build build
cmake --install build
```

This installs:

- `include/zmq_iroh.h`
- `lib/libzmq_iroh.a` (`zmq_iroh.lib` on MSVC)
- `lib/cmake/zmq-iroh/zmq-irohConfig.cmake` (exporting `zmq-iroh::zmq-iroh`)
- `lib/pkgconfig/zmq-iroh.pc`

Pass `-DZMQ_IROH_BUILD_TEST_TOOLS=ON` to also build and install `bin/zmq-iroh-legacy-greetings` for libzmq's legacy-greeting rejection test.

## Tests

```sh
cargo test --locked
```

## License

Distributed under MPL-2.0 with an ISC-licensed DHT component. See `LICENSE` and `NOTICE`.
