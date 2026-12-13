In a `let` or `rec` set, `a = a;` refers to itself and causes infinite
recursion when evaluated. Use `inherit a;` to read the outer `a`.
