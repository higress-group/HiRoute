# Test trust roots

These self-signed public CA certificates belong to HiRoute's trust-bundle parser
tests. Their private keys were discarded during generation. They do not authorize
any product endpoint or depend on an upstream SDK checkout.

To replace either certificate, run this command from this directory with `NAME`
set to `root` or `other-root`:

```sh
openssl req -x509 -newkey rsa:2048 -nodes -keyout /dev/null \
  -out "$NAME.pem" -subj "/CN=HiRoute test $NAME" -days 36500 \
  -addext 'basicConstraints=critical,CA:TRUE'
```
