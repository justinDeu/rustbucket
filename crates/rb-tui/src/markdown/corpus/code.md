```rust
use std::collections::HashMap;

/// Look up a key.
pub fn lookup(map: &HashMap<String, u32>, key: &str) -> Option<u32> {
    // check the hot map first
    let hit = map.get(key)?;
    println!("found {}", hit);
    Some(*hit + 1)
}
```

```python
def fib(n: int) -> int:
    """Return the nth Fibonacci number."""
    a, b = 0, 1
    for _ in range(n):
        a, b = b, a + b
    return a
```

```bash
set -euo pipefail
for f in *.rs; do
  echo "checking $f" # a comment
done
```

```json
{"name": "demo-app", "version": 1, "tags": ["a", "b"], "ok": true, "n": null}
```

```
plain fence without a language
    keeps its indentation
```

~~~toml
[package]
name = "demo"
version = "0.1.0"
~~~

```diff
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 fn main() {
-    old();
+    new();
 }
```

```unknownlang
let x = 1;
```

    indented code block
    second line

A very long line inside a fence has to wrap without losing any character:

```
0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789
```

Unterminated fence at the end of the text:

```rust
fn main() {
    let still_open = true;
