//! The Tart adapter at integration level: the `VmProvider` contract over `mayfly-fake-tart`
//! (`contract`), the shim and re-adoption across a killed daemon (`shim`), the process runner
//! (`runner`), the adapter's own promises about every `tart` call (`calls`), and the
//! `GuestTransport` contract over the fake's emulated guests (`guest`), and the `ImageStore`
//! contract over the fake's registry and launcher (`images`); `witness` is what the real-Tart suites keep of
//! a failed case, `world` how one of their worlds ends. On Linux both contracts run again over
//! mayfly's own launcher, run by the fake as a guest's program (`guest::real`, `images::real`).

mod calls;
mod contract;
mod guest;
mod homes;
mod images;
mod runner;
mod shim;
mod support;
mod witness;
mod world;
