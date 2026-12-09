# Update on a changed exit code keeps matching expectations

```scrut
$ cp "$TESTDIR"/*.mdtest .
```

Update a document whose testcases exit with a different code:

```scrut
$ "$SCRUT_BIN" update --replace --assume-yes --match-markdown '*.mdtest' exit-code.mdtest
Result: 1 document(s) of which 1 updated, 0 skipped and 0 unchanged
```

Only the exit codes and the mismatched line change. The `stderr` testcase still reads stderr and the glob is kept:

```scrut
$ sed -e 's/^\[2\]$/[3]/' -e 's/^old$/new/' "$TESTDIR/exit-code.mdtest" > expected.mdtest; diff expected.mdtest exit-code.mdtest
```

The updated document passes:

```scrut
$ "$SCRUT_BIN" test --match-markdown '*.mdtest' exit-code.mdtest
Result: 1 document(s) with 2 testcase(s): 2 succeeded, 0 failed and 0 skipped
```
