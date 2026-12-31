#!/bin/bash

cargo fmt --check &&
	cargo clippy --all-targets -- --deny warnings &&
	cargo test
