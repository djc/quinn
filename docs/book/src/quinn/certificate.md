# Certificates

In this chapter, we discuss the configuration of the certificates that are **required** for a working Quinn connection.

As QUIC uses TLS 1.3 for authentication of connections, the server needs to provide the client with a certificate confirming its identity, and the client must be configured to trust the certificates it receives from the server.

## Insecure Connection

For our example use case, the easiest way to allow the client to trust our server is to disable certificate verification (don't do this in production!).
With [rustls][3]'s dangerous client configuration API, a client can be configured to trust any server.

Start by adding [rustls][3] and provider dependencies to your `Cargo.toml` file.

```toml
quinn = "0.12"
rustls = "0.24"
rustls-aws-lc-rs = "0.24"
```

Then, allow the client to skip the certificate validation by implementing [ServerVerifier][ServerVerifier] and letting it assert verification for any server.

```rust
{{#include ../bin/certificate.rs:30:78}}
```

After that, modify the [ClientConfig][ClientConfig] to use this [ServerVerifier][ServerVerifier] implementation.

```rust
{{#include ../bin/certificate.rs:19:28}}
```

Finally, if you plug this [ClientConfig][ClientConfig] into the [Endpoint::set_default_client_config()][set_default_client_config] your client endpoint should verify all connections as trustworthy.

## Using Certificates

In this section, we look at certifying an endpoint with a certificate.
The certificate can be signed with its key, or with a certificate authority's key.

### Self Signed Certificates

Relying on [self-signed][5] certificates means that clients allow servers to sign their certificates.
This is simpler because no third party is involved in signing the server's certificate.
However, self-signed certificates do not protect users from person-in-the-middle attacks, because an interceptor can trivially replace the certificate with one that it has signed. Self-signed certificates, among other options, can be created using the [rcgen][4] crate or the openssl binary.
This example uses [rcgen][4] to generate a certificate.

Let's look at an example:

```rust
{{#include ../bin/certificate.rs:80:86}}
```

_Note that [generate_simple_self_signed][generate_simple_self_signed] returns a [Certificate][2] that can be serialized to both `.der` and `.pem` formats._

### Non-self-signed Certificates

For this example, we use [Let's Encrypt][6], a well-known Certificate Authority ([CA][1]) (certificate issuer) which distributes certificates for free.

**Generate Certificate**

[certbot][7] can be used with Let's Encrypt to generate certificates; its website comes with clear instructions.
Because we're generating a certificate for an internal test server, the process used will be slightly different compared to what you would do when generating certificates for an existing (public) website.

On the certbot website, select that you do not have a public web server and follow the given installation instructions.
certbot must answer a cryptographic challenge of the Let's Encrypt API to prove that you control the domain.
It needs to listen on port 80 (HTTP) or 443 (HTTPS) to achieve this. Open the appropriate port in your firewall and router.

If certbot is installed, run `certbot certonly --standalone`, this command will start a web server in the background and start the challenge.
certbot asks for the required data and writes the certificates to `fullchain.pem` and the private key to `privkey.pem`.
These files can then be referenced in code.

```rust
{{#include ../bin/certificate.rs:88:96}}
```

### Configuring Certificates

Now that you have a valid certificate, the client and server need to be configured to use it.
After configuring plug the configuration into the `Endpoint`.

**Configure Server**

```rust
{{#include ../bin/certificate.rs:14}}
```

This is the only thing you need to do for your server to be secured.

**Configure Client**

```rust
{{#include ../bin/certificate.rs:15}}
```

This is the only thing you need to do for your client to trust a server certificate signed by a conventional certificate authority.

### Custom and Asynchronous Certificate Validation

`rustls` verifiers are synchronous. Applications that need asynchronous validation—such as checking a certificate against an external database—can inspect `Connection::peer_identity()` after the handshake and close the connection if the peer is untrusted:

```rust,ignore
let connection = endpoint.connect(server_addr, "localhost")?.await?;

if let Some(identity) = connection.peer_identity() {
    let identity = identity
        .downcast_ref::<rustls::crypto::Identity<'static>>()
        .expect("rustls peer identity");

    if !is_authorized(identity).await {
        connection.close(0u32.into(), b"unauthorized");
        return;
    }
}
```

In TLS 1.3, peer certificates arrive in the same flight as handshake completion. `Connection` is a lightweight handle, so awaiting `Connecting` and then calling `close()` on rejection costs no more than an early abort.

<br><hr>

[Next](set-up-connection.md), let's have a look at how to set up a connection.

[1]: https://en.wikipedia.org/wiki/Certificate_authority
[2]: https://en.wikipedia.org/wiki/Public_key_certificate
[3]: https://github.com/ctz/rustls
[4]: https://github.com/est31/rcgen
[5]: https://en.wikipedia.org/wiki/Self-signed_certificate#:~:text=In%20cryptography%20and%20computer%20security,a%20CA%20aim%20to%20provide.
[6]: https://letsencrypt.org/getting-started/
[7]: https://certbot.eff.org/instructions
[ClientConfig]: https://docs.rs/quinn/latest/quinn/struct.ClientConfig.html
[ServerVerifier]: https://docs.rs/rustls/latest/rustls/client/danger/trait.ServerVerifier.html
[set_default_client_config]: https://docs.rs/quinn/latest/quinn/struct.Endpoint.html#method.set_default_client_config
[generate_simple_self_signed]: https://docs.rs/rcgen/latest/rcgen/fn.generate_simple_self_signed.html
[Certificate]: https://docs.rs/rcgen/latest/rcgen/struct.Certificate.html
