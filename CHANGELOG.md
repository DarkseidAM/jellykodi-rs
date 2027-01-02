# Changelog

## [0.10.0](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.9.0...v0.10.0) (2027-01-02)


### Features

* add LIBRARY_FORMAT_VERSION automatic background library refresh ([#55](https://github.com/DarkseidAM/jellykodi-rs/issues/55)) ([6c931d1](https://github.com/DarkseidAM/jellykodi-rs/commit/6c931d191192282cbfbd4792534a946bd85d58c4))
* **plugin:** add root browse menu and paged hub browsing ([#81](https://github.com/DarkseidAM/jellykodi-rs/issues/81)) ([ae05b31](https://github.com/DarkseidAM/jellykodi-rs/commit/ae05b31118e76c0fc070dbe8fd098ee2b8a36ae2))
* **widgets:** use Jellyfin recommendations for movie_recommendations ([#58](https://github.com/DarkseidAM/jellykodi-rs/issues/58)) ([919e8df](https://github.com/DarkseidAM/jellykodi-rs/commit/919e8df3d37bfda96abc615406509e56164e7c30))

## [0.9.0](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.8.2...v0.9.0) (2026-12-31)


### Features

* add setup wizard, server discovery and Quick Connect ([#52](https://github.com/DarkseidAM/jellykodi-rs/issues/52)) ([7350bfb](https://github.com/DarkseidAM/jellykodi-rs/commit/7350bfb6a92077fbf2ff39a5f80deb1951075e64))

## [0.8.2](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.8.1...v0.8.2) (2026-12-29)


### Bug Fixes

* review follow-ups (season plot, widget art/votes, API fields, shim refresh) ([#51](https://github.com/DarkseidAM/jellykodi-rs/issues/51)) ([a54bd44](https://github.com/DarkseidAM/jellykodi-rs/commit/a54bd4479f71071ab598b475e63290544ec48590))


### Documentation

* update README.md and AGENTS.md for v0.8.1 ([464524b](https://github.com/DarkseidAM/jellykodi-rs/commit/464524b57598ee17dee73510024571a46dbf5f17))

## [0.8.1](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.8.0...v0.8.1) (2026-12-29)


### Bug Fixes

* **ci:** add queue: max, live Pages feed version guard, and draft-for-SHA rerun recovery ([#33](https://github.com/DarkseidAM/jellykodi-rs/issues/33)) ([#47](https://github.com/DarkseidAM/jellykodi-rs/issues/47)) ([5b71e8a](https://github.com/DarkseidAM/jellykodi-rs/commit/5b71e8a9aacfe8e849d53cc162e6242b50ecf6ce))
* **config:** validate server_url scheme/host and positive numeric bounds ([#40](https://github.com/DarkseidAM/jellykodi-rs/issues/40)) ([995618f](https://github.com/DarkseidAM/jellykodi-rs/commit/995618fb6058df64f3b8c27c7ccc55f93d548bb0))
* **daemon,ws:** handle SIGTERM, honest startup online, and harden WS reconnect ([#41](https://github.com/DarkseidAM/jellykodi-rs/issues/41)) ([ffca197](https://github.com/DarkseidAM/jellykodi-rs/commit/ffca19796833af0ef93a5effbf08f8ab27c488dc))
* **ipc,shim:** restrict socket mode, bootstrap full config, log rotation, backoff, and doc accuracy ([#46](https://github.com/DarkseidAM/jellykodi-rs/issues/46)) ([d2898bb](https://github.com/DarkseidAM/jellykodi-rs/commit/d2898bb0055ce06bc8a75c2bbbf8bb28c38c7b13))
* **media:** HDR10+/DvProfile, tagged art URLs, episode version URL, duration and rating_type ([#42](https://github.com/DarkseidAM/jellykodi-rs/issues/42)) ([e8ee431](https://github.com/DarkseidAM/jellykodi-rs/commit/e8ee43161b1b76640a909757dd4cd7ef6f3c7d26))
* **playback:** encode PlaybackInfo, report real PlayMethod, stop transcodes, refresh EOF pos, remove stream_url prop ([#43](https://github.com/DarkseidAM/jellykodi-rs/issues/43)) ([0992032](https://github.com/DarkseidAM/jellykodi-rs/commit/0992032337a64df9a2f22c29e9bf8fbf2263f0c1))
* **schema:** support Kodi 21/22/23 MyVideos dynamically and harden staging/swap ([#44](https://github.com/DarkseidAM/jellykodi-rs/issues/44)) ([fdd7219](https://github.com/DarkseidAM/jellykodi-rs/commit/fdd721962c7b5fbf247f434bfe88221c9e33e85c))
* **sync:** WAL MapDb, cascading deletes, hash collision guard, and delta metadata updates ([#45](https://github.com/DarkseidAM/jellykodi-rs/issues/45)) ([21fa1dd](https://github.com/DarkseidAM/jellykodi-rs/commit/21fa1ddbc6830173d6d62bac114852f921c57f6d))

## [0.8.0](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.7.4...v0.8.0) (2026-12-28)


### Features

* **auth:** self-healing 2FA re-auth via app password and token cache ([c0dcc08](https://github.com/DarkseidAM/jellykodi-rs/commit/c0dcc080cf6cd3c6d495baeff520840eb28c845f))
* **auth:** self-healing 2FA re-auth via app password and token cache ([ee30fca](https://github.com/DarkseidAM/jellykodi-rs/commit/ee30fcaafb0ccb5dbcdc59f7f2e39bd4b9da659a))


### Bug Fixes

* **auth,sync:** address CodeRabbit review findings (fake stream ApiKey, WS 403 HTTP probe, last_error_gen) ([184bcaf](https://github.com/DarkseidAM/jellykodi-rs/commit/184bcaf123fe9e296bae0597fe14cc41a3d12886))
* **auth:** address CodeRabbit review findings (atomic 0600 config, cancel guard, HTTPS/no-redirect, cache identity, WS 403/retry) ([0a543fd](https://github.com/DarkseidAM/jellykodi-rs/commit/0a543fdc5cb877f77020f40a21f34e6f597c2881))
* **auth:** address PR review findings (0600 config, O_EXCL temp, 403 challenge check, user_id normalization) ([52872aa](https://github.com/DarkseidAM/jellykodi-rs/commit/52872aa4521b6f12f39a8bb00bcbc4bf0cc6f67d))
* **auth:** avoid substring fallback on valid JSON 403 bodies ([898fd1c](https://github.com/DarkseidAM/jellykodi-rs/commit/898fd1c658320f124119000283612338954ca399))
* **auth:** pass captured token directly into HTTP request headers ([ae6e1db](https://github.com/DarkseidAM/jellykodi-rs/commit/ae6e1db79657a9ff2d27ed3ea62069b4f850615b))
* **review:** strict post-sync widget retry and split WS 403 reauth test ([f78feae](https://github.com/DarkseidAM/jellykodi-rs/commit/f78feaec76008e94b6a9251c139eeae7a382bcaf))
* **security:** avoid user_id in probe URL and enforce transport check in is_token_auth_challenge ([0fbb624](https://github.com/DarkseidAM/jellykodi-rs/commit/0fbb624645af7a3898f8470d527ff241c26a83d7))
* **sync,ws:** use refresh_widgets_prime for post-sync retry, set_last_error on manual resync, and add WS 403 & error-gen tests ([953cc5a](https://github.com/DarkseidAM/jellykodi-rs/commit/953cc5abab63f3ad206eb2a628470d370fe756c8))
* **sync:** record post-sync widget refresh failure in last_error ([f995d13](https://github.com/DarkseidAM/jellykodi-rs/commit/f995d137a171babbd6dd54cc780193e5941a6794))

## [0.7.4](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.7.3...v0.7.4) (2026-12-27)


### Bug Fixes

* **ci:** address PR [#32](https://github.com/DarkseidAM/jellykodi-rs/issues/32) review findings on checkout ref, Pages condition, and breaking hidden commits ([37a1ab2](https://github.com/DarkseidAM/jellykodi-rs/commit/37a1ab239b6f0d7b0c13ef3f88981cef47cc7008))
* **ci:** enforce exact authorized release tag, e2e gate, and feed version guard ([a106a9f](https://github.com/DarkseidAM/jellykodi-rs/commit/a106a9f520a4b61b2933048fdae89e5ea97b84d7))
* **ci:** remove checkout_ref input to resolve CodeQL cache-poisoning alert and verify release SHA ([631d473](https://github.com/DarkseidAM/jellykodi-rs/commit/631d4735565b918965a964322b7df272d36b6688))
* **ci:** serialize deploy-pages and compare against highest published semver ([4aa39bb](https://github.com/DarkseidAM/jellykodi-rs/commit/4aa39bbb2765b1e3716b6cd34579d2cea6451b20))
* **ci:** serialize latest_check and GitHub Release publish in publish-release job ([a803a29](https://github.com/DarkseidAM/jellykodi-rs/commit/a803a291087002e74bc2d4d394e14ef6b559f0fe))
* replace hardcoded server URL with example placeholder ([#35](https://github.com/DarkseidAM/jellykodi-rs/issues/35)) ([663a45f](https://github.com/DarkseidAM/jellykodi-rs/commit/663a45fd21b681ca75267cee0bc7399af11984ef))


### Documentation

* update and modernize README.md ([acc4827](https://github.com/DarkseidAM/jellykodi-rs/commit/acc48274933477047826d20c9049a1b9c3fbfba7))


### CI/CD

* automate changelogs and releases with release-please ([ede25ea](https://github.com/DarkseidAM/jellykodi-rs/commit/ede25ead234abc9067ec3a793e015212115d32fb))
* automate changelogs and releases with release-please ([08ae71c](https://github.com/DarkseidAM/jellykodi-rs/commit/08ae71c217e9083079406de550c6ac9943bdba15))

## [0.7.3](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.7.1...v0.7.3) (2026-12-22)

### Summary

* NextUp parity and stop-time resume_pos ([d722ecf](https://github.com/DarkseidAM/jellykodi-rs/commit/d722ecfded3924d6dc3a8c3527a8337e4013f8ab))
* [#24](https://github.com/DarkseidAM/jellykodi-rs/pull/24): the fake NextUp models play history, so live parity sees the real UserData.LastPlayedDate shape again.
* [#23](https://github.com/DarkseidAM/jellykodi-rs/pull/23): a stop-time resume_pos stays authoritative until the server's resume list reflects it, so a stale rebuild cannot revert it.
* [#27](https://github.com/DarkseidAM/jellykodi-rs/pull/27)/[#28](https://github.com/DarkseidAM/jellykodi-rs/pull/28): the live-parity KodiSyncQueue delta probe uses bounded, merged windows instead of a fixed 2020 watermark, so the capture cannot time out.

### Bug Fixes

* **e2e:** keep empty delta groups and reject uncertified coverage ([e40a9d5](https://github.com/DarkseidAM/jellykodi-rs/commit/e40a9d533842a54851498c6b8dafe543a629b025))
* **e2e:** capture every KodiSyncQueue delta group across windows ([00e9dc1](https://github.com/DarkseidAM/jellykodi-rs/commit/00e9dc14fcd435a5d2e7bfb0c48e8221957cbb41))
* **e2e:** fail the delta capture instead of dropping entry coverage ([f75a915](https://github.com/DarkseidAM/jellykodi-rs/commit/f75a9156a4e28a4b1f929041be5e7018a4d2f347))
* **e2e:** bound the KodiSyncQueue delta window in live parity capture ([1a5e5b6](https://github.com/DarkseidAM/jellykodi-rs/commit/1a5e5b6191aaaa8a0461498cd4d816aba062547a))
* **widgets:** yield stop-time overlay to newer server progress ([#23](https://github.com/DarkseidAM/jellykodi-rs/pull/23)) ([cb07148](https://github.com/DarkseidAM/jellykodi-rs/commit/cb0714832f8e1b57b6003bc49e6c94f3a49e8038))
* **widgets:** harden stop-time overlay resolution ([#23](https://github.com/DarkseidAM/jellykodi-rs/pull/23)) ([fa8c769](https://github.com/DarkseidAM/jellykodi-rs/commit/fa8c769e7e8ddf58e5a7e1b3780e1d523e184a0a))
* **widgets:** keep the stop-time resume_pos authoritative over stale publishes ([#23](https://github.com/DarkseidAM/jellykodi-rs/pull/23)) ([b9fc657](https://github.com/DarkseidAM/jellykodi-rs/commit/b9fc657e249e72263fe683f1464c4a0b8003c4c9))
* **e2e:** model NextUp play history so parity sees LastPlayedDate ([#24](https://github.com/DarkseidAM/jellykodi-rs/pull/24)) ([9335d49](https://github.com/DarkseidAM/jellykodi-rs/commit/9335d49d6d4bc8a2bfa753381cd57f880a9a3333))
* cache played source duration and make EOF refresh test deterministic ([2ae84c1](https://github.com/DarkseidAM/jellykodi-rs/commit/2ae84c1f5282c47fc98cd3dc51559f9f7a48da22))
* don't infer completion from wall time when getTime is unavailable ([680718d](https://github.com/DarkseidAM/jellykodi-rs/commit/680718d30c3ed952f93bee887c5fe9d5f7fda01a))
* bound playback completion fallback by actual sample age ([8455e77](https://github.com/DarkseidAM/jellykodi-rs/commit/8455e77442fd9cb63de7ab8ca8a4b116b82fbbca))
* complete near-end playback when getTime is unavailable ([c445ea5](https://github.com/DarkseidAM/jellykodi-rs/commit/c445ea52775f038ed4da2aefd9d06adaadfb1331))
* classify playback end from live position and source duration ([c186503](https://github.com/DarkseidAM/jellykodi-rs/commit/c186503ff76c877bc4ff0d1105104d454a8efb63))
* avoid marking truncated EOF playback as completed ([bc21a36](https://github.com/DarkseidAM/jellykodi-rs/commit/bc21a364f3cedd6f620d7824512e21006b31678a))

### Documentation

* **e2e:** update the parity test count ([1e2795c](https://github.com/DarkseidAM/jellykodi-rs/commit/1e2795c754ceddfbaa7c7cecbeb0b5f9ccde3d08))

## [0.7.1](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.7.0...v0.7.1) (2026-12-21)

### Summary

* isolated box tier ([b21065c](https://github.com/DarkseidAM/jellykodi-rs/commit/b21065c01e203b12ede08009204e1451a041f4ce))

### Bug Fixes

* **e2e:** make box lock handoff atomic with bridge launch ([abed1c0](https://github.com/DarkseidAM/jellykodi-rs/commit/abed1c0d71d86643ad94f046527c7e1cd6193e57))
* **e2e:** reject box admissions while prior units remain active ([7fb9e05](https://github.com/DarkseidAM/jellykodi-rs/commit/7fb9e058cd90f958906ef7255a29c4aaf3e8e108))
* **e2e:** require root SSH user for box tier ([744db46](https://github.com/DarkseidAM/jellykodi-rs/commit/744db460b1f0b23e847964f97acf6e4853574968))
* **e2e:** move global box lock under root-only /run ([95d5204](https://github.com/DarkseidAM/jellykodi-rs/commit/95d5204271647bc6aa15800858a6d28659adad88))
* **e2e:** separate bridge identity and serialize box runs ([d2f58a3](https://github.com/DarkseidAM/jellykodi-rs/commit/d2f58a375fcbb78440b6b591ea709e3c2bdc0c70))
* **e2e:** drop bridge privileges and qualify box docs ([4985c04](https://github.com/DarkseidAM/jellykodi-rs/commit/4985c040dbb28bffd2e14fa77405841e6500ac4f))
* **e2e:** lock staging, snapshot SQLite consistently, isolate cleanup ([1877307](https://github.com/DarkseidAM/jellykodi-rs/commit/1877307de60d0677f3dff9d423935f560e23a378))
* **e2e:** harden isolated box bridge, admin plane, and cleanup ([5063ba3](https://github.com/DarkseidAM/jellykodi-rs/commit/5063ba380871f89b0a6d5e913bd79be9829dd496))
* **e2e:** scope artifact helper and bridge timeout ([4941435](https://github.com/DarkseidAM/jellykodi-rs/commit/494143545125476a9501b90aa722dc76b0c936de))
* **e2e:** isolate concurrent box runs and fixture handoff ([c5e5bb7](https://github.com/DarkseidAM/jellykodi-rs/commit/c5e5bb72a19d3180ef517b817b15c3fda99b8acf))
* **e2e:** verify systemd unit state before cleanup ([8eb4ea1](https://github.com/DarkseidAM/jellykodi-rs/commit/8eb4ea1edbe3c9f7f0efc39b70ac1b851cb31731))
* **e2e:** fail closed on cleanup and preserve SIGTERM exit ([5d96335](https://github.com/DarkseidAM/jellykodi-rs/commit/5d9633582822932d5ed5cb7de27f5449c49fa893))
* **e2e:** sandbox the isolated box unit and harden cleanup ([432e896](https://github.com/DarkseidAM/jellykodi-rs/commit/432e896662f2b0cdd9335ea2d8c5bddff6d38064))
* **e2e:** isolate the CoreELEC box tier from live Kodi ([a0a2404](https://github.com/DarkseidAM/jellykodi-rs/commit/a0a2404ba4154326d18401c15e2003d0114c9f07))

## [0.7.0](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.6.1...v0.7.0) (2026-12-20)

### Summary

* e2e simulation harness ([a73f59e](https://github.com/DarkseidAM/jellykodi-rs/commit/a73f59e39d619047c30b5a8810cfa36a13f5d8dc))

### Features

* make widget timeouts, ws backoff, and delta publish delay configurable ([174626d](https://github.com/DarkseidAM/jellykodi-rs/commit/174626dda9b13e0ea5265bf3d0a45bed636f2368))

### Bug Fixes

* **e2e:** address follow-up review findings ([1235856](https://github.com/DarkseidAM/jellykodi-rs/commit/1235856cb89b4611aa57e6289d5ccbc9d4d5bafb))
* **e2e:** address PR 14 review findings ([cbd8b04](https://github.com/DarkseidAM/jellykodi-rs/commit/cbd8b04af2202b171015346bd59d0834e801e512))
* **parity:** bound the segmented-episode scan for live capture ([ea296a1](https://github.com/DarkseidAM/jellykodi-rs/commit/ea296a1360a75b51e72ab76a0eb717b049934282))
* **e2e:** portable flock retry, claim-removal guard, pending qualification ([572f68c](https://github.com/DarkseidAM/jellykodi-rs/commit/572f68c78870fb846765a87fba3757e2369bc22c))
* **e2e:** serialize lock/claim state with a kernel flock ([418d93a](https://github.com/DarkseidAM/jellykodi-rs/commit/418d93abf37b826b90627949c50ea64219f14be3))
* **e2e:** make box lock/claim acquisition atomic and lengthen the AVI window ([27edd3b](https://github.com/DarkseidAM/jellykodi-rs/commit/27edd3b7ac7e8899422c4f0a770658a3e4a4f19e))
* **e2e:** only reclaim ownerless locks after a grace period ([864ee50](https://github.com/DarkseidAM/jellykodi-rs/commit/864ee50ef42d8854954898de8d4615a33d6dca27))
* **e2e:** recover interrupted lock acquisitions and qualify stale-lock removal ([eb9acf4](https://github.com/DarkseidAM/jellykodi-rs/commit/eb9acf4e7ac8f7f2194aad7bdf474b1f8e3ea676))
* **e2e:** clean up a failed rollback claim and qualify stale-lock removal ([a041eee](https://github.com/DarkseidAM/jellykodi-rs/commit/a041eeeaddfb3997956453c720114c84125a292d))
* **e2e:** keep the box lock through recovery and claim fresh rollbacks ([8e8e64d](https://github.com/DarkseidAM/jellykodi-rs/commit/8e8e64d0ec2ddee52011dc408a45aa460fc2ae5c))
* **e2e:** tighten box lock handoff and recovery guidance ([5e5c934](https://github.com/DarkseidAM/jellykodi-rs/commit/5e5c934a6df74cdfd31cb91eabb0505e14e7f5c9))
* **e2e:** poll fast enough for the synthetic AVI's short playing window ([a2bb75e](https://github.com/DarkseidAM/jellykodi-rs/commit/a2bb75e50923a884ef7f0b7b1e33dce7ce7b7c0f))
* **e2e:** complete box lock lifecycle and per-request gate snapshots ([711f846](https://github.com/DarkseidAM/jellykodi-rs/commit/711f846f596e8dbad65ecd5496018281c25b848b))
* **e2e:** serialize box access and tighten smoke cleanup ownership ([70241ae](https://github.com/DarkseidAM/jellykodi-rs/commit/70241ae1d7826f5c4e75ff5a656eccb83091f133))
* **e2e:** second review round — backup layout, readiness, session correlation ([4bff8ab](https://github.com/DarkseidAM/jellykodi-rs/commit/4bff8ab8208b32caf039a1f46786559695283096))
* **e2e:** close remaining review gaps in parity, RESYNC gate, and rollback identity ([ff44da6](https://github.com/DarkseidAM/jellykodi-rs/commit/ff44da6b21fadfebc61ae56ff0d31117c37c05cb))
* **e2e:** address PR review findings across all harness tiers ([c7c25a1](https://github.com/DarkseidAM/jellykodi-rs/commit/c7c25a15eacc170d256b006d0c4ace078dc5aec0))
* **e2e:** address final review findings ([5f7ef49](https://github.com/DarkseidAM/jellykodi-rs/commit/5f7ef497a947dbb6977f75c9e82d8e4e890d412c))
* **e2e:** collapse only dynamic keys in parity shapes ([212a64f](https://github.com/DarkseidAM/jellykodi-rs/commit/212a64f10b33a81e10f51fa3f6958cc0e94ce0e7))
* **e2e:** restore real field names in parity shapes and close fake gaps ([f733681](https://github.com/DarkseidAM/jellykodi-rs/commit/f73368100c53971f20dc7581d0ab89dce5b5e514))
* **e2e:** amend box smoke restart semantics and enable the full CI leg ([cdc570c](https://github.com/DarkseidAM/jellykodi-rs/commit/cdc570c6e282fe2fc81dda3944202b36e610d16e))
* **ci:** surface kodi-container failures as warnings outside tags ([f5af3a5](https://github.com/DarkseidAM/jellykodi-rs/commit/f5af3a5581b6f45cd76292a4d3a6cfe1cff677f3))
* **shim:** gate Up Next notify on service.upnext and close daemon log handles ([cbb7f05](https://github.com/DarkseidAM/jellykodi-rs/commit/cbb7f05a258f67fcaea3d39c418710a54df524fd))
* **e2e:** fail loudly on a third swap outcome instead of xfailing ([713c72c](https://github.com/DarkseidAM/jellykodi-rs/commit/713c72c37f8e3bfc4f398b6eab0cc0517cc8bafc))
* **e2e:** model jf-ep-sib-alt as the sibling shape the daemon reconciles ([7420c2e](https://github.com/DarkseidAM/jellykodi-rs/commit/7420c2e804c83e6b52fbc7f68c4162b4a526891d))
* **e2e:** use Actor credit types in fixture and settle sibling_map coverage ([c53ee94](https://github.com/DarkseidAM/jellykodi-rs/commit/c53ee948655edddd7d7a006e29b3a698a5a09a13))
* **shim:** end the directory when the version dialog is cancelled ([ce2263f](https://github.com/DarkseidAM/jellykodi-rs/commit/ce2263fffac6d16a0ec5bd021fc34e742eccbc31))
* **e2e:** close HTTPError in auth-reject test to keep warning gate clean ([e1e347f](https://github.com/DarkseidAM/jellykodi-rs/commit/e1e347f39f10db4312f2899b9af229edb30d2cae))
* **e2e:** fail fast on fake startup and close its event loop ([3c3e164](https://github.com/DarkseidAM/jellykodi-rs/commit/3c3e16486653e862d5e61a5311c35290ec0f141e))
* **e2e:** give /Shows/NextUp EnableResumable observable semantics ([9aad6af](https://github.com/DarkseidAM/jellykodi-rs/commit/9aad6af5a0c65fe9ced5ac29d881f2aac2fec11f))

### Code Refactoring

* add lib target, shared test util, and IPC integration tests ([0ba3754](https://github.com/DarkseidAM/jellykodi-rs/commit/0ba37547c511ead8ac77c86350f85de5690f8857))

### Documentation

* document the E2E harness tiers, CI policy, and refresh the knowledge graph ([216c300](https://github.com/DarkseidAM/jellykodi-rs/commit/216c3008c2f25458045d9bc47dc3b2d339f7ebcb))

### CI/CD

* **e2e:** bound live parity to 10 minutes ([54b84b7](https://github.com/DarkseidAM/jellykodi-rs/commit/54b84b7257e38f2b27fcc9b7e0d00ec49aec55cb))
* **e2e:** use a Tailscale OAuth client instead of a 90-day auth key ([d211fae](https://github.com/DarkseidAM/jellykodi-rs/commit/d211faeb82dcda0bcd13040838ac465956b5b4d5))
* run the full suite on MRs and literally everything on release tags ([44d3439](https://github.com/DarkseidAM/jellykodi-rs/commit/44d34392be89939bea330bc40a6d8ea5bd83dd8f))

## [0.6.1](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.6.0...v0.6.1) (2026-12-13)

### Summary

* widget refresh coordination ([d3d7983](https://github.com/DarkseidAM/jellykodi-rs/commit/d3d79834fa30608b480044e67630ee92e7d9bbe9))

### Bug Fixes

* **widgets:** round five review fixes for priming and library coverage ([03d953e](https://github.com/DarkseidAM/jellykodi-rs/commit/03d953ea9f966d6077f2d8410923ff5fc1f8516a))
* **sync:** retry the initial widget rebuild when the cache is cold ([81b20a8](https://github.com/DarkseidAM/jellykodi-rs/commit/81b20a834ea37caff14cd47c00bace573b6e7f32))
* **widgets:** round four review fixes for independent publication ([81b4065](https://github.com/DarkseidAM/jellykodi-rs/commit/81b40652542bd185f853f7b41056a94407700a16))
* **widgets:** keep AbortOnDrop handle owned while joining ([7216509](https://github.com/DarkseidAM/jellykodi-rs/commit/72165090573ddbb5a0e30413081dc4e82f945fbe))
* **widgets:** publish every refresh group as it completes ([adb61cd](https://github.com/DarkseidAM/jellykodi-rs/commit/adb61cdb21d20fdeb0488012692a9edd1feb5cbe))
* **widgets:** round three review fixes for stop and refresh ordering ([73c9001](https://github.com/DarkseidAM/jellykodi-rs/commit/73c9001c40cbf7cec7d23283dee69224fbce2563))
* **widgets:** give Full-only widgets their own publication watermark ([3066167](https://github.com/DarkseidAM/jellykodi-rs/commit/30661679d0b455aed3b2b90540990627edeb248d))
* **widgets:** run manual refreshes independently within the socket budget ([2cb551e](https://github.com/DarkseidAM/jellykodi-rs/commit/2cb551e218d30373785f00514fa111889c25cf44))
* **widgets:** satisfy manual refreshes only from a post-registration run ([6b0ed12](https://github.com/DarkseidAM/jellykodi-rs/commit/6b0ed12fd7f2beb8d65c1f1c79b26e69929e69f3))
* **widgets:** cover late stop publications with a widget generation ([26e2fc5](https://github.com/DarkseidAM/jellykodi-rs/commit/26e2fc5c0c5ebe203da4913e4d7cf4b52993b3e1))
* **widgets:** register the stop guard before replying to the EVENT ([1aad94d](https://github.com/DarkseidAM/jellykodi-rs/commit/1aad94d5ad96ecd591709f94bf5de016c77f4a2c))
* **widgets:** resolve second review round on refresh coordination ([e8f753b](https://github.com/DarkseidAM/jellykodi-rs/commit/e8f753b03c97a4ec41fd777d235f8e287dfde55e))
* **sync:** refresh widgets after a nonempty startup catch-up ([8f9cb09](https://github.com/DarkseidAM/jellykodi-rs/commit/8f9cb09fb0946adf4fe98d32db15b9c3ba513ff4))
* **widgets:** address review findings on refresh coordination ([4e898e6](https://github.com/DarkseidAM/jellykodi-rs/commit/4e898e6d3de4066ee55caca68ee69ad499e775c6))
* **widgets:** populate next-up seconds after playback stop ([cbee79d](https://github.com/DarkseidAM/jellykodi-rs/commit/cbee79dd9e9dab2c5ce23bb487c81f07f9d35359))

## [0.6.0](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.5.4...v0.6.0) (2026-12-12)

### Summary

* full resync hardening ([38e0b52](https://github.com/DarkseidAM/jellykodi-rs/commit/38e0b526ca74fef940637b7d21fc1835d6c3114b))

### Features

* **sync:** harden full resync flow ([77e0034](https://github.com/DarkseidAM/jellykodi-rs/commit/77e0034c81fc10a023816b0046b2620fe9fa2ffe))

### Bug Fixes

* **sync:** discard partial staging on cancellation and shutdown ([3f509e6](https://github.com/DarkseidAM/jellykodi-rs/commit/3f509e6536f19cf36908c3cccb4c9e293af46479))
* **sync:** treat map path metadata errors as unreadable, not empty ([23327c6](https://github.com/DarkseidAM/jellykodi-rs/commit/23327c62a0c5d234ed0cb3129b7b20d4ac84d966))
* **sync:** fail closed on unreadable baseline and clamp poll period ([be91afe](https://github.com/DarkseidAM/jellykodi-rs/commit/be91afe6058293cfbdf0798a3dec4426664170ec))
* **sync:** compare shrink guard in map-row units ([5bf0ca2](https://github.com/DarkseidAM/jellykodi-rs/commit/5bf0ca245200294aa5763c2c3ec6577d3b9f0431))
* **sync:** address full-resync review findings ([8bdf861](https://github.com/DarkseidAM/jellykodi-rs/commit/8bdf8617fd94d8282ada234199c1f711098a1c12))

## [0.5.4](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.5.3...v0.5.4) (2026-12-10)

### Summary

* enable useFolderNames on tvshows root path ([690fb12](https://github.com/DarkseidAM/jellykodi-rs/commit/690fb129db39ab97b7adc064cfa0127927bf4c59))

### Bug Fixes

* **sync:** set useFolderNames=1 on tvshows root path ([be9f216](https://github.com/DarkseidAM/jellykodi-rs/commit/be9f2164e772337be9794cfecee172ac8c593409))

## [0.5.3](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.5.2...v0.5.3) (2026-12-05)

### Summary

* multi-version up next and KodiSyncQueue delta sync ([6d3d900](https://github.com/DarkseidAM/jellykodi-rs/commit/6d3d900eda96a71ed3f5254caedd9d157a8d6122))

### Bug Fixes

* **sync:** keep sibling coverage and same-title shows complete ([602b7e0](https://github.com/DarkseidAM/jellykodi-rs/commit/602b7e09c23038bb2fbef956799b93338e190f42))
* **sync:** close review races in stop updates, deltas, and series identity ([872f0c6](https://github.com/DarkseidAM/jellykodi-rs/commit/872f0c64c67d0c2dc320f215fd2d494bb5027043))
* **sync:** clear sibling_map_v atomically in rebuild_from_pass ([75050d0](https://github.com/DarkseidAM/jellykodi-rs/commit/75050d0da7d458b31f3f2ff9bd90c8819514baef))
* **sync:** retry sibling_map backfill on poll/delta and defer marker until siblings persist ([c5693c5](https://github.com/DarkseidAM/jellykodi-rs/commit/c5693c51079251ae7ac24927ca0ff5116c1b1c04))
* **sync:** backfill sibling_map on upgrade for existing map databases ([cfb62f1](https://github.com/DarkseidAM/jellykodi-rs/commit/cfb62f120eebf9be27b1b2c84b6e7ca155ea8a6c))
* **sync:** persist sibling_map in MapDb for default-source fallback lookup ([6f268b5](https://github.com/DarkseidAM/jellykodi-rs/commit/6f268b5248a183c4140306b5e891defb4881f127))
* **sync:** resolve unmapped sibling file_id locally and force mid-delta interleaving in test ([eca5e61](https://github.com/DarkseidAM/jellykodi-rs/commit/eca5e617378ad663f8ffb2f8a35ad4e7527fe5f2))
* **sync,ipc:** lock begin_local_userdata, map sibling on stop, and add e2e interleaving test ([ce7f6e4](https://github.com/DarkseidAM/jellykodi-rs/commit/ce7f6e48da7d74d55164234c345fa82241b5d20a))
* **sync,ipc:** guard queued live inserts under userdata_lock and test write orders ([ea911e5](https://github.com/DarkseidAM/jellykodi-rs/commit/ea911e5497fb3bf28d3127129e1cbe73766f8830))
* **sync,state:** validate global userdata_epoch before all sibling userdata writes ([f769a91](https://github.com/DarkseidAM/jellykodi-rs/commit/f769a91d0a82d0c37041070b94010edf179127c4))
* **sync,ipc:** serialize userdata writes with in-flight guard and avoid post-report increment ([a2aabb9](https://github.com/DarkseidAM/jellykodi-rs/commit/a2aabb96dc90d31c20f81ede040b066ee2460489))
* **sync,ipc:** atomic userdata transactions, ipc/delta coordination, and pre-fetch delta boundary ([787d037](https://github.com/DarkseidAM/jellykodi-rs/commit/787d03704e7461e6566100044ace997548266c6f))
* **sync:** use season worklist and track gone seasons during delta recheck ([3e6aea2](https://github.com/DarkseidAM/jellykodi-rs/commit/3e6aea2f1bdd3d0c6f5dbfed3963062b5e13f35b))
* **sync:** reconcile parent-season 404 before inserting episodes ([3d1f088](https://github.com/DarkseidAM/jellykodi-rs/commit/3d1f088339ca79ba4e89cab680f057be0dc9e1b8))
* **sync,playback:** propagate missing-season fetch errors and isolate optional timeouts ([9913884](https://github.com/DarkseidAM/jellykodi-rs/commit/9913884c61be8bb1b7a895018d79330ce4591c3e))
* **sync,playback:** budget optional episode context and propagate delta fetch errors ([7bcb61a](https://github.com/DarkseidAM/jellykodi-rs/commit/7bcb61ad7fd299153cfb34c71a1a076dee26dd61))
* **sync,playback:** address PR [#8](https://github.com/DarkseidAM/jellykodi-rs/pull/8) review findings ([615d703](https://github.com/DarkseidAM/jellykodi-rs/commit/615d70319a5667f7b615c34b8d8704f6cbf27ed7))
* **upnext,sync:** multi-version adjacent lookup, play_url handoff, and KodiSyncQueue delta sync ([d97e95e](https://github.com/DarkseidAM/jellykodi-rs/commit/d97e95ec52a1941c15bf8cf30c784dc862bd31c2))

## [0.5.2](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.5.1...v0.5.2) (2026-12-01)

### Summary

* fix service.upnext JSON-RPC handoff on AV start ([40e9fe7](https://github.com/DarkseidAM/jellykodi-rs/commit/40e9fe73b4314f77a338ab34256e6d599cc6a0a9))

### Bug Fixes

* **upnext:** guard session cleanup and notify with play_session_id ([51b1384](https://github.com/DarkseidAM/jellykodi-rs/commit/51b1384c1ede9171f5a6407d6f1469cb2d98b317))
* **upnext:** send upnext_data via JSONRPC.NotifyAll on AV start ([9f1e2ef](https://github.com/DarkseidAM/jellykodi-rs/commit/9f1e2efa627aa25b8f61604728ae2dd390e6c760))

## [0.5.1](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.5.0...v0.5.1) (2026-12-01)

### Summary

* HTTP/1.1 sync speedups and live Kodi DB refresh ([b3cf92a](https://github.com/DarkseidAM/jellykodi-rs/commit/b3cf92a304c097b54b2bab2ce3ecf71a3d4ed340))

### Bug Fixes

* **sync:** bump library_gen before map/delta error propagation and fail fast on transient batch exhaustion ([905654c](https://github.com/DarkseidAM/jellykodi-rs/commit/905654cd5916e0f76555d670beae7979dba1d837))
* **sync:** retry transient errors during per-item media-source isolation ([c71bcff](https://github.com/DarkseidAM/jellykodi-rs/commit/c71bcff9d73d50a2915885aa4d6e6aa35bf15c81))
* **sync:** retry only transient errors, isolate failed batches, and always notify pending restart ([b89fbc3](https://github.com/DarkseidAM/jellykodi-rs/commit/b89fbc3340a679ffcaf2fc634d040ea7f39124f3))
* **sync:** retry/fail media-source batches and observe needs_restart transitions independently ([e8672cb](https://github.com/DarkseidAM/jellykodi-rs/commit/e8672cb87011622ae30bb525b68ea9c858d83d05))
* **sync:** set needs_restart before map error, retry/fail boxset errors, and fsync backup dir ([5da6bac](https://github.com/DarkseidAM/jellykodi-rs/commit/5da6bac263ecebcbdcf82346a946fea50d2f56bb))
* **sync:** address PR [#3](https://github.com/DarkseidAM/jellykodi-rs/pull/3) review findings on backup safety, pagination, and status polling ([e0dbc96](https://github.com/DarkseidAM/jellykodi-rs/commit/e0dbc962cbf77ce5c372fd8570ca2d80573487df))
* publish Pages with the current artifact actions ([e586b7a](https://github.com/DarkseidAM/jellykodi-rs/commit/e586b7ab8ce46a4fd5821cd0118830d026fce180))

### Performance Improvements

* **sync:** use HTTP/1.1, batch versions & collections, and live-refresh Kodi DB ([531bb6c](https://github.com/DarkseidAM/jellykodi-rs/commit/531bb6c16c2ff2557ceb5761b2740efd2a230278))

## [0.5.0](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.4.2...v0.5.0) (2026-11-30)

### Summary

* Kodi metadata, Up Next, and episode versions ([4d23639](https://github.com/DarkseidAM/jellykodi-rs/commit/4d2363920ef62267589a32c859cab49bea0bb7e3))

### Features

* fill Kodi metadata, Up Next, and episode versions ([cc176de](https://github.com/DarkseidAM/jellykodi-rs/commit/cc176de02a729f188b37cbebd24b1dd999178156))

### Bug Fixes

* stop paging episodes after AdjacentTo ([0fd7c93](https://github.com/DarkseidAM/jellykodi-rs/commit/0fd7c93886dcfec6adc7d833274ad1ff5e1d78bf))
* keep delta moving and avoid a full episode scan ([882e5eb](https://github.com/DarkseidAM/jellykodi-rs/commit/882e5ebef646e2a52d86f5ec053245babf78c486))
* address review notes on versions and Up Next ([38dfe5e](https://github.com/DarkseidAM/jellykodi-rs/commit/38dfe5ecbddad4f7e75654ca20c2f25f2d13b8b2))

## [0.4.2](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.4.1...v0.4.2) (2026-11-22)

### Summary

* multi-version library parity and playback prompt ([f60a58f](https://github.com/DarkseidAM/jellykodi-rs/commit/f60a58fd82c73a0523e0e70ed7545b0ae5e0611e))

## [0.4.1](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.4.0...v0.4.1) (2026-11-22)

### Summary

* keep full sync alive when names collide ([aeddd0a](https://github.com/DarkseidAM/jellykodi-rs/commit/aeddd0a9ce965bab55b69dbe4066b96bbc7cd0f1))

## [0.4.0](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.3.5...v0.4.0) (2026-11-22)

### Summary

* fill Kodi library links and ship settings, search, and boot reload ([bc77909](https://github.com/DarkseidAM/jellykodi-rs/commit/bc77909c61248ed0a7c1b48a2cee294b3bdf386a))

## [0.3.5](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.3.4...v0.3.5) (2026-11-21)

### Summary

* retry transient network errors during sync and reduce default concurrency to 3 ([43e889c](https://github.com/DarkseidAM/jellykodi-rs/commit/43e889cbedc300d36d0936fe3757dc098932abe3))

## [0.3.4](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.3.3...v0.3.4) (2026-11-21)

### Bug Fixes

* **sync:** merge seasons and episodes across alternate series IDs into single tvshow ([99acb91](https://github.com/DarkseidAM/jellykodi-rs/commit/99acb91dc1dbdaf43df34f4123869d5c2ecdc917))

## [0.3.3](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.3.2...v0.3.3) (2026-11-21)

### Summary

* resume prompt parity and stream seek reliability ([f7490b8](https://github.com/DarkseidAM/jellykodi-rs/commit/f7490b8f28eb354017f87ba80c277aaa4bf691e0))

### Bug Fixes

* **service:** import xbmcgui in service.py ([a42d044](https://github.com/DarkseidAM/jellykodi-rs/commit/a42d044a58eead217b838558a57bb9d1fe634a34))
* **playback:** prompt resume for plugin widget clicks and guarantee seek on HTTP stream start ([96975be](https://github.com/DarkseidAM/jellykodi-rs/commit/96975be24bef3817ef38a5360b4fd01db9a53072))

## [0.3.2](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.3.1...v0.3.2) (2026-11-21)

### Bug Fixes

* **playback:** fix seek resume reporting parity and replace deprecated Kodi APIs with InfoTagVideo ([2c0d8b2](https://github.com/DarkseidAM/jellykodi-rs/commit/2c0d8b253375c17734b796e165fd137544341dc3))

## [0.3.1](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.3.0...v0.3.1) (2026-11-21)

### Bug Fixes

* **playback:** filter external subtitles to text formats to eliminate Please Wait freeze ([9d5d78d](https://github.com/DarkseidAM/jellykodi-rs/commit/9d5d78dbcf5d4aedc0c04bfe4a2433c706776a86))

## [0.3.0](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.12...v0.3.0) (2026-11-21)

### Features

* **parity:** v0.3.0 full parity with official jellyfin-kodi & jellycon ([c533c42](https://github.com/DarkseidAM/jellykodi-rs/commit/c533c42172f898fb398d20b1b19c0ab6098fa32d))

### Bug Fixes

* **widget:** pass hdrtype directly into VideoStreamDetail and addStreamInfo ([392dffc](https://github.com/DarkseidAM/jellykodi-rs/commit/392dffc747d80346922b0f10b73b641aa75d3b76))

## [0.2.12](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.11...v0.2.12) (2026-11-15)

### Summary

* stream details (resolution, audio codec, HDR/DV) and episode metadata parity ([3e04427](https://github.com/DarkseidAM/jellykodi-rs/commit/3e0442741ea4163c51d3e0386a8b2c3cbf42ce7e))

## [0.2.11](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.10...v0.2.11) (2026-11-15)

### Summary

* Arctic widget boot-race fix & invoker isolation ([54ce3ae](https://github.com/DarkseidAM/jellykodi-rs/commit/54ce3aec1d9f0bb704193c1e843d256e99c2b150))

## [0.2.10](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.9...v0.2.10) (2026-11-15)

### Summary

* ungroup latest episodes for widgets ([7f97d3b](https://github.com/DarkseidAM/jellykodi-rs/commit/7f97d3be8bdbaf4431155aee59f4aefd3a838a63))

## [0.2.9](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.8...v0.2.9) (2026-11-15)

### Summary

* fix collections/series widget browse ([2827814](https://github.com/DarkseidAM/jellykodi-rs/commit/28278144165d5e6f06b558f92b8db1de6097fdf4))

## [0.2.8](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.7...v0.2.8) (2026-11-15)

### Summary

* sync overhaul — ordered passes, pipeline, season fix ([c4ee249](https://github.com/DarkseidAM/jellykodi-rs/commit/c4ee24975b9955c2fd48c728fd391a03e8f1be4d))

## [0.2.7](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.6...v0.2.7) (2026-11-15)

### Summary

* backfill Series metadata over season placeholders ([27fc9f3](https://github.com/DarkseidAM/jellykodi-rs/commit/27fc9f3b619babfc315099e9f66a8847c8260dee))

## [0.2.6](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.5...v0.2.6) (2026-11-15)

### Summary

* MyVideos150 movie_view parity ([22f0ead](https://github.com/DarkseidAM/jellykodi-rs/commit/22f0ead035c0e751ce1f6803b943ad67760931ce))

## [0.2.5](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.4...v0.2.5) (2026-11-15)

### Summary

* full JellyCon-parity widget set + search ([3849cf4](https://github.com/DarkseidAM/jellykodi-rs/commit/3849cf46428a961ffce285467a01a6a91375d7a0))

## [0.2.4](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.3...v0.2.4) (2026-11-14)

### Summary

* faster sync defaults (page 1000, concurrency 8) ([281f3aa](https://github.com/DarkseidAM/jellykodi-rs/commit/281f3aa85002cbe7b78d80d39c1577df4eb3351b))

## [0.2.3](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.2...v0.2.3) (2026-11-14)

### CI/CD

* native ubuntu-24.04-arm builds; stop killing live sync ([3380aae](https://github.com/DarkseidAM/jellykodi-rs/commit/3380aaefccdc6d06a74b52039b0e29690162ad56))

## [0.2.2](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.1...v0.2.2) (2026-11-14)

### Bug Fixes

* MyVideos149 schema + service autostart (v0.2.2) ([a4337d7](https://github.com/DarkseidAM/jellykodi-rs/commit/a4337d796275ef1ce1139b723c5f53c4e8b795de))

## [0.2.1](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.2.0...v0.2.1) (2026-11-14)

### Summary

* fix addon.xml version sed clobber ([4ecfa07](https://github.com/DarkseidAM/jellykodi-rs/commit/4ecfa070f15b7687e063b92f7a0bd50efdd3aa4b))

### Bug Fixes

* **ci:** move addon version scripts out of workflow YAML ([9cd93c2](https://github.com/DarkseidAM/jellykodi-rs/commit/9cd93c2272ca430c4f32b424177432533b2d386f))

## [0.2.0](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.1.0...v0.2.0) (2026-11-14)

### Summary

* with Kodi repository + GitHub Pages feed ([170f4e1](https://github.com/DarkseidAM/jellykodi-rs/commit/170f4e14eac18fdd4eeec51961fd201478b17a2b))

### Bug Fixes

* make clippy -D warnings clean and enforce in CI ([49bdff4](https://github.com/DarkseidAM/jellykodi-rs/commit/49bdff4be384c3920ca9aeaa94c2b7384ec6be1d))
* **ci:** grant contents:write for tag releases ([255713e](https://github.com/DarkseidAM/jellykodi-rs/commit/255713ebb4b40ae6a276bc6e92d876fa7dcf2109))

## 0.1.0 (2026-11-14)

### Features

* Jellyfin 12 hybrid CoreELEC client (Rust sidecar + Kodi shim) ([24ecb38](https://github.com/DarkseidAM/jellykodi-rs/commit/24ecb38d2806434757d547d8bdfcec2de2868eed))
