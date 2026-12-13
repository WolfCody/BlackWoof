# Release signing — BLACK WOOF

RC1 candidate version: 1.0.0-rc1, versionCode 5. Ordinary CI builds remain disposable test builds. Do not publish them as Stable. Use a permanent key for the first public release and all upgrades. No key is generated or stored in this repository.

## Owner setup (on a trusted local computer)

Generate the key once, offline, with JDK keytool. Use a strong password, prompted interactively, and keep a protected backup outside the repository. Use the same password for the store and key because the existing builder expects it.

```sh
keytool -genkeypair -v -keystore blackwoof-release.jks -storetype JKS -alias blackwoof -keyalg RSA -keysize 4096 -validity 10000 -dname "CN=BLACK WOOF"
```

Set repository or protected release-environment secrets KEYSTORE_B64 (base64 of that file), KEYSTORE_PASS (password); alias defaults to blackwoof. Never paste the key or password into a chat, commit, log, or artifact. Base64 is encoding, not encryption. Local backups and access controls matter.

For a trusted release build, export RELEASE_SIGNING=1 and supply those secrets through the environment. The builder refuses a missing permanent key/password in this mode; do not use its default disposable signing for releases. Verify the APK and record the certificate fingerprint using apksigner verify --print-certs. Compare that fingerprint on subsequent releases; do not publish if different. Upgrade test: install the signed RC, then a later versionCode signed with the same key without uninstalling. Existing disposable CI builds may need a one-time uninstall (data will be lost). Android app sandbox and allowBackup=false protect ordinary preferences; no AES dependency is needed for non-secret UI options. Release publication is still a separate owner decision. Do not expose signing secrets to pull-request jobs.
