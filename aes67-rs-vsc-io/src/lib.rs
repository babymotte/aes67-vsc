/*
 *  Copyright (C) 2025 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

//! Connects AES67 streams to an audio device with a fixed number of channels.
//!
//! The device exposes the virtual sound card to the host. Which stream channel is patched to which
//! device channel is decided by the management agent's routing; the [`engine`] moves the audio in a
//! backend's real-time thread, and the [`handler::MatrixIoHandler`] keeps it in step with the streams
//! the management agent starts and stops. Backends implement [`handler::Backend`].

pub mod engine;
pub mod handler;
