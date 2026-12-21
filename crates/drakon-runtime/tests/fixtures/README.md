# Test fixtures

`service_account_key.pem` is a throwaway RSA key made only for tests. It signs the JWTs in the Google Cloud
service-account tests (`src/auth_jwt.rs`, `tests/auth_flow.rs`) and is not registered with any Google Cloud
project, so it grants no access.
