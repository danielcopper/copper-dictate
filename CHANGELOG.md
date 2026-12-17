# Changelog

## [0.5.0](https://github.com/danielcopper/copper-dictate/compare/v0.4.0...v0.5.0) (2026-12-17)


### Features

* **gateway:** answer OpenAI batch transcription requests ([#98](https://github.com/danielcopper/copper-dictate/issues/98)) ([bfa3309](https://github.com/danielcopper/copper-dictate/commit/bfa3309568b2792babf25eb3e4c47bb77da3259c)), closes [#94](https://github.com/danielcopper/copper-dictate/issues/94)
* **overlay:** reveal the agreed words one by one ([#95](https://github.com/danielcopper/copper-dictate/issues/95)) ([796fbd3](https://github.com/danielcopper/copper-dictate/commit/796fbd37b92caf555d23f837501a911eebf01a4e)), closes [#92](https://github.com/danielcopper/copper-dictate/issues/92)

## [0.4.0](https://github.com/danielcopper/copper-dictate/compare/v0.3.0...v0.4.0) (2026-12-17)


### Features

* **gateway:** send the agreed words one by one ([#91](https://github.com/danielcopper/copper-dictate/issues/91)) ([9ebe050](https://github.com/danielcopper/copper-dictate/commit/9ebe050c7bf3837fd5b6831d1e6874f1183a5be5)), closes [#88](https://github.com/danielcopper/copper-dictate/issues/88)


### Performance Improvements

* send a live window at most every 300 ms by default ([#89](https://github.com/danielcopper/copper-dictate/issues/89)) ([e1bf577](https://github.com/danielcopper/copper-dictate/commit/e1bf57782a09d84c08dff43a1d0206bd4f2d87e8)), closes [#80](https://github.com/danielcopper/copper-dictate/issues/80)

## [0.3.0](https://github.com/danielcopper/copper-dictate/compare/v0.2.0...v0.3.0) (2026-12-16)


### Features

* **gateway:** correct the text through a Dictate endpoint ([#84](https://github.com/danielcopper/copper-dictate/issues/84)) ([997dea4](https://github.com/danielcopper/copper-dictate/commit/997dea40521ac2965b8175d6d2bf2c82acae0407)), closes [#77](https://github.com/danielcopper/copper-dictate/issues/77)
* **gateway:** serve the final text over the realtime transcription protocol ([#81](https://github.com/danielcopper/copper-dictate/issues/81)) ([d936050](https://github.com/danielcopper/copper-dictate/commit/d936050050a70a2eca432df294f83d38a26dab06)), closes [#75](https://github.com/danielcopper/copper-dictate/issues/75)
* **gateway:** stream the agreed live text as deltas ([#83](https://github.com/danielcopper/copper-dictate/issues/83)) ([6afc6c2](https://github.com/danielcopper/copper-dictate/commit/6afc6c25eea073deb64ad5a7ca034bd81434879c)), closes [#76](https://github.com/danielcopper/copper-dictate/issues/76)

## [0.2.0](https://github.com/danielcopper/copper-dictate/compare/v0.1.0...v0.2.0) (2026-12-15)


### Features

* correct the final text and allow a live server alone ([#53](https://github.com/danielcopper/copper-dictate/issues/53)) ([f98b781](https://github.com/danielcopper/copper-dictate/commit/f98b7813e61c8334b09afd4642d5da2d92d3c4a9)), closes [#44](https://github.com/danielcopper/copper-dictate/issues/44) [#35](https://github.com/danielcopper/copper-dictate/issues/35)
* **correction:** apply explicit spoken self-corrections ([#64](https://github.com/danielcopper/copper-dictate/issues/64)) ([829fc48](https://github.com/danielcopper/copper-dictate/commit/829fc484888306261e1b783c0a40d78d41b61ffc)), closes [#59](https://github.com/danielcopper/copper-dictate/issues/59)
* **insertion:** paste a long text in pieces Claude Code shows in full ([#67](https://github.com/danielcopper/copper-dictate/issues/67)) ([9796dd9](https://github.com/danielcopper/copper-dictate/commit/9796dd9860f0a9d06659f74b2b06712175a2e489)), closes [#60](https://github.com/danielcopper/copper-dictate/issues/60)
* show the live text in the overlay ([#50](https://github.com/danielcopper/copper-dictate/issues/50)) ([c04546a](https://github.com/danielcopper/copper-dictate/commit/c04546ac5000d55ce79d8f564d9ef923c54830e9)), closes [#15](https://github.com/danielcopper/copper-dictate/issues/15)


### Bug Fixes

* **correction:** let the time limit grow with the text ([#71](https://github.com/danielcopper/copper-dictate/issues/71)) ([c78a542](https://github.com/danielcopper/copper-dictate/commit/c78a542131457db8e858f9c44db9efc28a3fd616)), closes [#69](https://github.com/danielcopper/copper-dictate/issues/69)
* **deps:** update serde off the yanked 1.0.229 ([#68](https://github.com/danielcopper/copper-dictate/issues/68)) ([d015cf8](https://github.com/danielcopper/copper-dictate/commit/d015cf8380cc5882a2a59c0117380e49fdc12e91))
* **deps:** update serde_json for RUSTSEC-2026-0649 and -0650 ([#62](https://github.com/danielcopper/copper-dictate/issues/62)) ([9418ddd](https://github.com/danielcopper/copper-dictate/commit/9418dddd3b7dd3e24950a84fcb5f13ddffa630f3))
* **insertion:** paste only once no modifier key is held ([#63](https://github.com/danielcopper/copper-dictate/issues/63)) ([461c35d](https://github.com/danielcopper/copper-dictate/commit/461c35d5a666be1658256b558cea0a3cf8cbf467)), closes [#54](https://github.com/danielcopper/copper-dictate/issues/54)

## 0.1.0 (2026-12-04)


### Features

* add a reference deployment for the live server ([#48](https://github.com/danielcopper/copper-dictate/issues/48)) ([ef08a6e](https://github.com/danielcopper/copper-dictate/commit/ef08a6ee4b513860533ddc8a524f2df4986ce95c)), closes [#13](https://github.com/danielcopper/copper-dictate/issues/13)
* insert the final text at the cursor on KDE Plasma ([#26](https://github.com/danielcopper/copper-dictate/issues/26)) ([b088011](https://github.com/danielcopper/copper-dictate/commit/b08801175c3f6da837808e6f7c36b7cf3685d991)), closes [#7](https://github.com/danielcopper/copper-dictate/issues/7)
* keep a failed dictation and offer a retry ([#38](https://github.com/danielcopper/copper-dictate/issues/38)) ([f7a6216](https://github.com/danielcopper/copper-dictate/commit/f7a62167f92fdb7eeffc12f9ceb2b388952e0580)), closes [#12](https://github.com/danielcopper/copper-dictate/issues/12)
* record with a toggle command and print the final text ([#21](https://github.com/danielcopper/copper-dictate/issues/21)) ([5ac73e7](https://github.com/danielcopper/copper-dictate/commit/5ac73e7c0ca37ff28511b19eb43c1c82f36b0e71)), closes [#6](https://github.com/danielcopper/copper-dictate/issues/6)
* replace recurring misrecognitions in the final text ([#37](https://github.com/danielcopper/copper-dictate/issues/37)) ([16f2bdf](https://github.com/danielcopper/copper-dictate/commit/16f2bdfa519722438eeb7268688a46592184eefc)), closes [#11](https://github.com/danielcopper/copper-dictate/issues/11)
* send a vocabulary prompt from the term list and keep a repeated last sentence once ([#34](https://github.com/danielcopper/copper-dictate/issues/34)) ([3840270](https://github.com/danielcopper/copper-dictate/commit/3840270e4f02eda9dc8f0e446a854ab39741b7f7)), closes [#10](https://github.com/danielcopper/copper-dictate/issues/10)
* show the recording state in an overlay ([#40](https://github.com/danielcopper/copper-dictate/issues/40)) ([4dd10f1](https://github.com/danielcopper/copper-dictate/commit/4dd10f1a4d61a159674e891fdcab31900e577a95)), closes [#14](https://github.com/danielcopper/copper-dictate/issues/14)
* start, stop and cancel with global shortcuts and start with the KDE session ([#28](https://github.com/danielcopper/copper-dictate/issues/28)) ([49349e7](https://github.com/danielcopper/copper-dictate/commit/49349e798928a1cf9aa6e5a5e40eeb773ce215c2)), closes [#8](https://github.com/danielcopper/copper-dictate/issues/8)
* trim silence and discard recordings without speech ([#31](https://github.com/danielcopper/copper-dictate/issues/31)) ([4372521](https://github.com/danielcopper/copper-dictate/commit/4372521ae02d08ae839eb11671cb38fa0a26afd6)), closes [#9](https://github.com/danielcopper/copper-dictate/issues/9)
