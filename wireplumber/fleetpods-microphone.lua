-- SPDX-License-Identifier: MIT
log = Log.open_topic ("s-fleetpods-microphone")
local linking, common, managed = require ("linking-utils"), require ("common-utils"), {}

local function hiresMic (nodes, addr)
  return nodes:lookup { Constraint { "node.name", "=", "fleetpods.hires-microphone", type = "pw" }, Constraint { "api.bluez5.address", "=", addr, type = "pw" } }
end

SimpleEventHook {
  name = "fleetpods/microphone-target", before = "linking/find-defined-target",
  interests = { EventInterest { Constraint { "event.type", "=", "select-target" } } },
  execute = function (event)
    local _, objects, _, props, flags = linking:unwrap_select_target_event (event)
    local addr = (props["node.name"] or ""):match ("^bluez_capture_internal%.(.+)$")
    if not addr then return end
    for target in objects:iterate { type = "SiLinkable" } do
      local node = target:get_associated_proxy ("node")
      if node and node.properties["node.name"] == "fleetpods.hires-microphone" and node.properties["api.bluez5.address"] == addr then
        managed[addr] = true; flags.has_defined_target = true; flags.has_node_defined_target = true; flags.can_passthrough = false
        event:set_data ("target", target); return
      end
    end
  end,
}:register ()

SimpleEventHook {
  name = "fleetpods/keep-playback-profile", before = "switch-profile@autoswitch-bluetooth-profile",
  interests = { EventInterest { Constraint { "event.type", "=", "autoswitch-bluez-headset-profile" } } },
  execute = function (event)
    local src = event:get_source ()
    local dev = src:call ("get-object-manager", "device"):lookup { Constraint { "bound-id", "=", event:get_data ("device-id"), type = "gobject" } }
    if not dev then return end
    local addr = dev.properties["api.bluez5.address"]
    if managed[addr] or (addr and hiresMic (src:call ("get-object-manager", "node"), addr)) then event:stop_processing () end
  end,
}:register ()

SimpleEventHook {
  name = "fleetpods/hide-duplicate-input",
  interests = { EventInterest { Constraint { "event.type", "=", "node-added" } } },
  execute = function (event)
    local nodes = event:get_source ():call ("get-object-manager", "node")
    for input in nodes:iterate { Constraint { "node.name", "matches", "bluez_input.*", type = "pw" } } do
      local addr = (input.properties["node.name"] or ""):match ("^bluez_input%.(.+)$")
      if addr and hiresMic (nodes, addr) then log:notice ("hiding duplicate BlueZ input for " .. addr); input:request_destroy () end
    end
  end,
}:register ()

SimpleEventHook {
  name = "fleetpods/microphone-controls",
  interests = {
    EventInterest { Constraint { "event.type", "=", "device-params-changed" }, Constraint { "event.subject.param-id", "=", "Route" }, Constraint { "device.api", "=", "bluez5" } },
    EventInterest { Constraint { "event.type", "=", "node-added" } },
  },
  execute = function (event)
    local src = event:get_source ()
    local nodes = src:call ("get-object-manager", "node")
    for dev in src:call ("get-object-manager", "device"):iterate { Constraint { "device.api", "=", "bluez5", type = "pw" } } do
      local addr = dev.properties["api.bluez5.address"]
      local mic = addr and hiresMic (nodes, addr)
      if mic then
        managed[addr] = true
        local input = nodes:lookup { Constraint { "node.name", "=", "bluez_input." .. addr, type = "pw" } }
        for param in dev:iterate_params ("Route") do
          local route = common.parseParam (param, "Route")
          if route and route.direction == "Input" and route.props then
            local props, vols = route.props.properties, { "Spa:Float" }
            for _, v in ipairs (props.channelVolumes or { 1.0 }) do table.insert (vols, v) end
            if input then input:set_param ("Props", Pod.Object { "Spa:Pod:Object:Param:Props", "Props", mute = props.mute or false, channelVolumes = Pod.Array (vols), params = Pod.Struct { "monitor.channel-volumes", true } }) end
            mic:set_param ("Props", Pod.Object { "Spa:Pod:Object:Param:Props", "Props", mute = props.mute or false, channelVolumes = Pod.Array { "Spa:Float", 1.5 } })
            break
          end
        end
      end
    end
  end,
}:register ()
