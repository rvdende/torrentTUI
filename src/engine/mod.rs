//! The engine half of the app: `torrent` owns the librqbit session and the
//! command loop, `watch` handles the watch-folder cleanup librqbit does not do,
//! `compression` turns NTFS compression off on files being downloaded,
//! `leftovers` removes what is left of unselected files when a torrent is
//! deleted with its files kept, `rates` turns librqbit's byte counters into
//! speeds and ETAs steady enough to read, and `health_capture` overhears the
//! tracker and UPnP outcomes librqbit logs but never exposes through its API.

pub mod compression;
pub mod health_capture;
pub mod leftovers;
pub mod rates;
pub mod torrent;
pub mod watch;
