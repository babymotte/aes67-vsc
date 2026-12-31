#!/bin/bash

sudo systemctl stop aes67-alsa-vsc.service
. .env

cd snd-aes67vsc && make && cd .. || exit $?

sudo rmmod snd_aes67vsc
sudo modprobe snd-pcm && sudo insmod snd-aes67vsc/snd-aes67vsc.ko || exit $?

cargo build --package aes67-rs-alsa-vsc || exit $?
sudo setcap 'cap_net_bind_service+ep cap_sys_nice+ep cap_sys_time+ep cap_net_admin+ep cap_ipc_lock+ep' ./target/debug/aes67-rs-alsa-vsc || exit $?
sudo chmod 666 /dev/aes67vsc || exit $?
RUST_BACKTRACE=1 RUST_LOG="aes67_rs_ui=info,aes67_rs_alsa_vsc::session_manager=warn,aes67_rs::monitoring=warn,aes67_rs::monitoring::backend::log=info,statime=warn,worterbuch=warn,tosub=warn,sap_rs=warn,aes67_rs::buffer::sender=debug,aes67_rs::receiver=info,info" ./target/debug/aes67-rs-alsa-vsc --config ./config.yaml --data-dir ./data
