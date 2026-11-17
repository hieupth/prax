# prax-tool-selector-cactus

Experimental: shrink the advertised toolset per step. **Optimizer, never guard**: engine absent/failing ⇒ full toolset + visible warning. The `SelectorEngine` seam targets Cactus Compute's Needle (on-device tool calling via cactus-sys FFI — needs CMake/C++20, not in this toolchain yet); the `HeuristicSelector` fallback (deterministic keyword relevance with a floor) works today.

## Check it yourself

```sh
cargo test -p prax-tool-selector-cactus
cargo clippy -p prax-tool-selector-cactus --all-targets -- -D warnings
```
