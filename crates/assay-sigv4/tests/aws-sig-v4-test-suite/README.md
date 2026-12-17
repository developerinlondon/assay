# AWS SigV4 signing test suite

Copied from the `v4` directory of the AWS Common Runtime test suite,
<https://github.com/awslabs/aws-c-auth/tree/v0.9.0/tests/aws-signing-test-suite>,
as redistributed in the `aws-sigv4` crate. Copyright Amazon.com, Inc. or its
affiliates; licensed under Apache-2.0, the same licence as this crate.

`double-url-encode` is an older-format case (no `context.json`) that the
`aws-sigv4` crate added for non-S3 double encoding.

`tests/aws_vectors.rs` runs every case, in both header and query-string form.
