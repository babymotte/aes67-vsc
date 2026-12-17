-- WirePlumber 0.4: give the cards of the snd-aes67vsc module the Pro Audio profile, so that every
-- channel is passed through as it is (AUX0 = device channel 1) instead of being treated as a
-- surround speaker and up- or downmixed. A profile chosen by hand later still takes precedence.
-- Installed to /etc/wireplumber/main.lua.d/ by install-alsa.sh.
table.insert(alsa_monitor.rules, {
  matches = {
    {
      { "device.name", "matches", "alsa_card._sys_devices_virtual_misc_aes67vsc_card*" },
    },
  },
  apply_properties = {
    ["device.profile"] = "pro-audio",
  },
})
