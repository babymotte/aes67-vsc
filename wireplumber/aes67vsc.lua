-- Creates the PipeWire nodes of the cards of the snd-aes67vsc kernel module (WirePlumber 0.5 and later).
--
-- WirePlumber's own ALSA monitor can't give each channel of a card a name, so 50-aes67vsc.conf turns it
-- off for these cards, and this script takes over. It creates one sink and one source per card, like
-- the Pro Audio profile does: every channel is passed through as it is. Patched channels are named
-- after the AES67 streams, e.g. "1 Laptop - Left", the others are just "2" etc.
--
-- The virtual sound card writes the names to a file right before it creates the card. PipeWire applies
-- them when it opens the card, so later changes show when the virtual sound card is started again.
-- Installed to /usr/local/share/wireplumber/scripts/ by install-alsa.sh.

local log = Log.open_topic ("s-aes67vsc")

local CARD_PATTERN = "_sys_devices_virtual_misc_aes67vsc_card"

-- the nodes of each card, by the monitor's object ID
local cards = {}

-- the names file of the service, or that of an instance run by this user; only one of them runs
local function readNames ()
  local dirs = { "/run" }
  local runtime_dir = os.getenv ("XDG_RUNTIME_DIR")
  if runtime_dir then
    table.insert (dirs, runtime_dir)
  end

  for _, dir in ipairs (dirs) do
    local path = dir .. "/aes67-alsa-vsc/channel-names.json"
    if GLib.access (path, "r") then
      local ok, names = pcall (function ()
        local conf = Conf (path, { ["as-section"] = "names" })
        local err = conf:open ()
        if err then
          error (err)
        end
        return conf:get_section_as_json ("names"):parse ()
      end)
      if ok and type (names) == "table" then
        return names
      end
      log:warning ("Could not read " .. path .. ": " .. tostring (names))
    end
  end
  log:notice ("No channel names found")
  return {}
end

local function createNode (props, name, stream, names)
  local playback = stream == "playback"
  local direction = playback and "output" or "input"
  local card = props["api.alsa.card"]

  local node_props = {
    ["factory.name"] = playback and "api.alsa.pcm.sink" or "api.alsa.pcm.source",
    ["media.class"] = playback and "Audio/Sink" or "Audio/Source",
    -- the names the nodes have with the Pro Audio profile, so that settings for them stay valid
    ["node.name"] = "alsa_" .. direction .. "." .. name .. ".pro-" .. direction .. "-0",
    ["node.nick"] = props["api.alsa.card.name"],
    -- JACK applications see nodes with the same description as one client, in which the inputs and
    -- outputs would have the same port names
    ["node.description"] = props["api.alsa.card.name"] .. (playback and " Out" or " In"),
    ["node.group"] = "pro-audio-" .. card,
    ["node.pause-on-idle"] = false,
    ["device.icon-name"] = "audio-card-analog",
    ["api.alsa.path"] = "hw:" .. card .. ",0",
    ["api.alsa.pcm.card"] = card,
    ["api.alsa.pcm.stream"] = stream,
    ["api.alsa.disable-tsched"] = true,
    ["api.alsa.headroom"] = 0,
    ["priority.driver"] = playback and 1500 or 2500,
    ["priority.session"] = playback and 1500 or 2500,
  }
  for k, v in pairs (props) do
    if k:find ("^api%.alsa%.card%..*") or k:find ("^alsa%..*") then
      node_props[k] = v
    end
  end

  if names and #names > 0 then
    local position = {}
    for i = 1, #names do
      position[i] = "AUX" .. (i - 1)
    end
    node_props["audio.channels"] = #names
    node_props["audio.position"] = Json.Array (position):to_string ()
    node_props["node.channel-names"] = Json.Array (names):to_string ()
    -- no "playback_" or "capture_" in front, the names are long enough
    node_props["node.device-port-name-prefix"] = ""
  else
    -- as many as the card has
    node_props["audio.channels"] = 64
  end

  local node = Node ("adapter", node_props)
  node:activate (Features.ALL, function (_, err)
    if err then
      log:warning ("Failed to create " .. node_props["node.name"] .. ": " .. tostring (err))
    else
      log:info ("Created " .. node_props["node.name"])
    end
  end)
  return node
end

-- global, so that it outlives this chunk
aes67vsc_monitor = SpaDevice ("api.alsa.enum.udev", {})
if not aes67vsc_monitor then
  log:warning ("PipeWire's ALSA plugin is missing, AES67 cards will not be available")
  return
end

aes67vsc_monitor:connect ("create-object", function (_, id, _, _, props)
  local name = (props["device.name"] or props["device.bus-id"] or props["device.bus-path"] or "")
      :gsub ("([^%w_%-%.])", "_")
  if not name:find (CARD_PATTERN, 1, true) then
    return
  end
  local names = readNames ()
  cards[id] = {
    createNode (props, name, "playback", names.outputs),
    createNode (props, name, "capture", names.inputs),
  }
end)

aes67vsc_monitor:connect ("object-removed", function (_, id)
  for _, node in ipairs (cards[id] or {}) do
    -- a node that is still being created has no global object yet
    pcall (function () node:request_destroy () end)
  end
  cards[id] = nil
end)

aes67vsc_monitor:activate (Feature.SpaDevice.ENABLED)
