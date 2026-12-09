# Update keeps the bodies of `jsonschema` and `interactive` testcases

```scrut
$ [[ "$(uname)" == "Linux" ]] || [[ "$(uname)" == "Darwin" ]] || exit 80   # Skip on Windows: PTY interactive
```

```scrut
$ cp "$TESTDIR"/*.mdtest .
```

A document whose `jsonschema` and `interactive` testcases pass is left as it is:

```scrut
$ "$SCRUT_BIN" update --replace --assume-yes --match-markdown '*.mdtest' passing.mdtest
Result: 1 document(s) of which 0 updated, 0 skipped and 1 unchanged
```

```scrut
$ diff "$TESTDIR/passing.mdtest" passing.mdtest
```

Mismatching `jsonschema` testcases, including one with a wrong exit code, are kept as they are and do not stop the update of the next document:

```scrut
$ "$SCRUT_BIN" update --replace --assume-yes --match-markdown '*.mdtest' mismatch.mdtest plain.mdtest 2>/dev/null | tail -n 1
Result: 2 document(s) of which 1 updated, 0 skipped and 1 unchanged
```

```scrut
$ diff "$TESTDIR/mismatch.mdtest" mismatch.mdtest
```

```scrut
$ grep -x new plain.mdtest
new
```
