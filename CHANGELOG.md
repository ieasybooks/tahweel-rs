# Changelog

## [0.2.1](https://github.com/ieasybooks/tahweel-rs/compare/v0.2.0...v0.2.1) (2026-12-13)


### Bug Fixes

* **checkpoint:** delimit a complete final record before resuming appends ([e022732](https://github.com/ieasybooks/tahweel-rs/commit/e0227322a4e39776bb9f83978699a1db149553bf))
* **checkpoint:** keep shared pages until every overlapping run finishes ([60878af](https://github.com/ieasybooks/tahweel-rs/commit/60878af4c6b6838f04d4f9b32e08823726f668c1))
* **checkpoint:** propagate read failures without resetting saved pages ([c91ce5a](https://github.com/ieasybooks/tahweel-rs/commit/c91ce5a92139e6605300fc4d399fab3d15953158))
* **checkpoint:** retain memory-only results until the run returns ([a12639f](https://github.com/ieasybooks/tahweel-rs/commit/a12639faf8293f789cea2895270d2aa11c875989))
* **cli:** handle failed progress and completion streams without panicking ([94a75bf](https://github.com/ieasybooks/tahweel-rs/commit/94a75bffde4ca5ba5168ac76a446913db1e9aa4e))
* **cli:** reserve active Drive files before planning JSON outputs ([dd57dba](https://github.com/ieasybooks/tahweel-rs/commit/dd57dba85ce366880817f561db311b9cc1db4dbc))
* **deps:** restore locked dependency checks with compatible PDFium, JSON and URL releases ([d455bd0](https://github.com/ieasybooks/tahweel-rs/commit/d455bd0db757384d90519c9413954d4847cfb7db))
* **drive:** keep account holds after the final retryable response ([d0c8006](https://github.com/ieasybooks/tahweel-rs/commit/d0c80061bfcd29a1974002ecda596770070fad44))
* **drive:** preserve status and retry delay on truncated error bodies ([c78eb60](https://github.com/ieasybooks/tahweel-rs/commit/c78eb60580ff609a5b981f55edaf07fd375d6e6e))
* **drive:** recover ambiguous uploads before repeating a create ([1481c31](https://github.com/ieasybooks/tahweel-rs/commit/1481c3191ac43d8b932fa7ae8b18d223eeaf30a9))
* **drive:** refuse partial responses before checkpointing page text ([163468d](https://github.com/ieasybooks/tahweel-rs/commit/163468dd0d243382282e27e4e60f72998738d28c))
* **drive:** reject out-of-range retry deadlines during token exchange ([f6c7355](https://github.com/ieasybooks/tahweel-rs/commit/f6c735588bd508ab438ecda83692d690e0b88561))
* **drive:** release waiting uploads when their account becomes unavailable ([d309572](https://github.com/ieasybooks/tahweel-rs/commit/d309572a846e36c9894959002e59f7f70eee1413))
* **drive:** report a partial token response without rejecting credentials ([00712b5](https://github.com/ieasybooks/tahweel-rs/commit/00712b504c7c9ac1e1b00de90bd1ca4d8f2d8b57))
* **drive:** require an idle local owner before startup deletion ([e9fe057](https://github.com/ieasybooks/tahweel-rs/commit/e9fe0574cba04570802ec4498475f4e286ba3421))
* **drive:** retry failed OAuth writes before reusing refreshed tokens ([997130c](https://github.com/ieasybooks/tahweel-rs/commit/997130c0477f831a539b845c59aa7f2242684a13))
* **drive:** stop cyclic cleanup pagination before it blocks OCR ([4c702c4](https://github.com/ieasybooks/tahweel-rs/commit/4c702c44b25480350f7ed8b0934a679d0777ac75))
* **input:** report unreadable directory entries instead of skipping documents ([e728f00](https://github.com/ieasybooks/tahweel-rs/commit/e728f006b2ece3277e8198dbe077940abade8395))
* **output:** fit long Unicode names and suffixes within component limits ([9673f90](https://github.com/ieasybooks/tahweel-rs/commit/9673f90b54836372c2b83a80f7136416374f8459))
* **output:** protect explicit files that fail discovery ([d1a7fa9](https://github.com/ieasybooks/tahweel-rs/commit/d1a7fa94c9ba7cb90eb2b3b7b4b4aa9eb8d43da0))
* **output:** publish staged files only while the conversion is alive ([0a7f821](https://github.com/ieasybooks/tahweel-rs/commit/0a7f8216a7272dfc6f185a184b33466137b81177))
* **page:** check decoded pixel allocations before reading image data ([7b7fd2f](https://github.com/ieasybooks/tahweel-rs/commit/7b7fd2f58b50b8ca56f9bdc54d3d41a0f5d920f7))
* **page:** composite transparency on white before resizing OCR images ([695362b](https://github.com/ieasybooks/tahweel-rs/commit/695362b4d16e0085f233eb20b0da8664df0bd793))
* **page:** fit oversized rasters within JPEG dimensions before encoding ([50b5274](https://github.com/ieasybooks/tahweel-rs/commit/50b5274378b8665116565c7de197c73e455d6f45))
* **pipeline:** leave blocking workers available for checkpoint and output writes ([36cba7f](https://github.com/ieasybooks/tahweel-rs/commit/36cba7f9b80c560a542ae95d2431f9595c7369e2))
* preserve OCR progress, output ownership and Drive retries ([47a62b1](https://github.com/ieasybooks/tahweel-rs/commit/47a62b17ab6c148ec24bfd97d7e91a61a45aac18))
* protect OCR inputs, checkpoint recovery and Drive requests ([36aaef6](https://github.com/ieasybooks/tahweel-rs/commit/36aaef6125f7fd60794ff553c8e435354c871dce))

## [0.2.0](https://github.com/ieasybooks/tahweel-rs/compare/v0.1.1...v0.2.0) (2026-10-25)


### ⚠ BREAKING CHANGES

* **drive:** let Drive detect the OCR language

### Features

* **drive:** let Drive detect the OCR language ([90172ba](https://github.com/ieasybooks/tahweel-rs/commit/90172baf670e90efb86f1f56957a04399d0359da))
* **drive:** load service-account keys from JSON text ([161c7c7](https://github.com/ieasybooks/tahweel-rs/commit/161c7c7249fbe74038d907cf7b0cc4af14dac84b))
* **drive:** lower concurrency when requests time out ([3985656](https://github.com/ieasybooks/tahweel-rs/commit/398565658cade8f3408ff522fd1ac3cc12631bfe))

## [0.1.1](https://github.com/ieasybooks/tahweel-rs/compare/v0.1.0...v0.1.1) (2026-10-25)


### Bug Fixes

* **drive:** stop cutting off uploads that take more than a minute ([9503bb9](https://github.com/ieasybooks/tahweel-rs/commit/9503bb96dcf0151bd9f2da305a7363f2653994e2))
* **drive:** stop cutting off uploads that take more than a minute ([ebe0f2d](https://github.com/ieasybooks/tahweel-rs/commit/ebe0f2d4cbc157e7020862f123274ae70272720c))

## 0.1.0 (2026-10-25)


### Features

* **cli:** add the tahweel command ([12755ee](https://github.com/ieasybooks/tahweel-rs/commit/12755ee4db1ec12eb5236548740939adc1200885))
* **core:** add the recognizer interface ([109872e](https://github.com/ieasybooks/tahweel-rs/commit/109872ec5f0f62af1061b012938e71f50fcdbd8a))
* **core:** discover inputs and write txt, docx and json ([e26855e](https://github.com/ieasybooks/tahweel-rs/commit/e26855e6cff20a04d9d2723b0c3e58ebaadfb840))
* **core:** render pages and run the OCR pipeline ([fe9956d](https://github.com/ieasybooks/tahweel-rs/commit/fe9956d4a3dcd1502e1bc9432a40023f76a8b211))
* **drive:** recognize pages with Google Drive and service accounts ([2a0074e](https://github.com/ieasybooks/tahweel-rs/commit/2a0074ec29d75f20334feb0c4feccf8f5c06b0f3))
* **drive:** sign in with Google in the browser ([7f366d7](https://github.com/ieasybooks/tahweel-rs/commit/7f366d7b3f0d167d52f9b6ecdcc8eb516380728a))
* use defaults measured on Arabic book pages ([9c16f0a](https://github.com/ieasybooks/tahweel-rs/commit/9c16f0a4ed62fe29c175fc08029275c37fa7c8e8))
