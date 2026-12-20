# Release signing — BLACK WOOF

RC3 candidate version: 1.0.0-rc3, versionCode 7. Ordinary CI builds remain disposable test builds. Do not publish them as Stable. Use a permanent key for the first public release and all upgrades. No key is generated or stored in this repository.

## Owner setup (on a trusted local computer)

Generate the key once, offline, with JDK keytool. Use a strong password, prompted interactively, and keep a protected backup outside the repository. Use the same password for the store and key because the existing builder expects it.

```sh
keytool -genkeypair -v -keystore blackwoof-release.jks -storetype JKS -alias blackwoof -keyalg RSA -keysize 4096 -validity 10000 -dname "CN=BLACK WOOF"
```

Set repository or protected release-environment secrets KEYSTORE_B64 (base64 of that file), KEYSTORE_PASS (password); alias defaults to blackwoof. Never paste the key or password into a chat, commit, log, or artifact. Base64 is encoding, not encryption. Local backups and access controls matter.

For a trusted release build, export RELEASE_SIGNING=1 and supply those secrets through the environment. The builder refuses a missing permanent key/password in this mode; do not use its default disposable signing for releases. Verify the APK and record the certificate fingerprint using apksigner verify --print-certs. Compare that fingerprint on subsequent releases; do not publish if different. Upgrade test: install the signed RC, then a later versionCode signed with the same key without uninstalling. Existing disposable CI builds may need a one-time uninstall (data will be lost). Android app sandbox and allowBackup=false protect ordinary preferences; no AES dependency is needed for non-secret UI options. Release publication is still a separate owner decision. Do not expose signing secrets to pull-request jobs.

## Official certificate pinned by the owner

Public certificate SHA-256 (not the APK file hash):

```
62:39:2D:CE:02:D2:6D:08:EB:B7:97:CA:7C:43:B4:B2:ED:20:60:9D:90:85:27:D8:0C:19:A3:11:80:F0:99:BD
```

Canonical pin: `android/release-cert.sha256`. The release signer refuses a mismatching certificate and the APK verifier checks it again. The official build checks the current signer through Android PackageManager once before loading the native engine, including cold starts from the tile/service. No extra permissions, JNI exports, network or recurring checks. Ordinary test builds do not enforce the runtime pin; their random signer must fail the official verifier. This is a deterrent, not unbreakable DRM: a modified open-source build can remove the check but cannot sign with your private key.

After merging and successful full CI on main, configure Settings → Environments → release: allow only main and, if available, require owner approval. Prefer environment secrets over repository-wide secrets; never expose them to untrusted workflows. Run Actions → official-apk → Run workflow → main. Only the signing step receives secrets; the build step has none. The job uploads the signed APK and a separate file SHA-256, not a GitHub Release. Missing secrets or wrong signer fail the job. Verify the artifact on Android before publication. The private key is not accessible to this assistant, and its presence in secrets is not inferred from the fingerprint. Existing test installations signed by other certificates may require uninstalling (losing local settings) once. Do not publish an RC as Stable.

RC3 only: a successful push CI on the exact main commit triggers official-apk (versionCode 7 / 1.0.0-rc3, release absent). The gate has no signing secrets; only the existing release-environment signing step receives them. The publisher runs only after the official job and main CI succeed, verifies the exact APK hash, pinned certificate, package and version, and publishes a prerelease without overwriting existing releases. The normal manual workflow remains available. Physical-device acceptance is pending; RC3 is not Stable.
