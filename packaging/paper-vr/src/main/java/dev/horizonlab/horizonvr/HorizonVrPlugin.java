package dev.horizonlab.horizonvr;

import java.io.ByteArrayOutputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.HashMap;
import java.util.Map;
import java.util.UUID;
import org.bukkit.entity.Player;
import org.bukkit.event.EventHandler;
import org.bukkit.event.Listener;
import org.bukkit.event.player.PlayerQuitEvent;
import org.bukkit.plugin.java.JavaPlugin;
import org.bukkit.plugin.messaging.PluginMessageListener;

/**
 * Relays VR players' poses on {@code vivecraft:data}, as Horizon's own server does: a hello is
 * answered (so the client sends its VR data), and each VR player's state goes to the players
 * tracking it as an uber packet, its world scale and height after it. Written from the packet
 * layout Horizon's client speaks (the payload's first byte names it, floats big-endian); no
 * Vivecraft code.
 */
public final class HorizonVrPlugin extends JavaPlugin implements PluginMessageListener, Listener {
    static final String CHANNEL = "vivecraft:data";

    static final byte VERSION = 0;
    static final byte REQUEST_DATA = 1;
    static final byte WORLD_SCALE = 5;
    static final byte UBER = 8;
    static final byte HEIGHT = 12;
    static final byte NETWORK_VERSION = 15;
    static final byte IS_VR_ACTIVE = 17;
    static final byte PLAYER_STATE = 18;

    /** The network version spoken: the first after the legacy one. */
    static final byte PROTOCOL = 0;
    /** The smallest state: seated, the head, then each hand with its handedness. */
    static final int MIN_STATE = 1 + 28 + (1 + 28) * 2;
    /** The largest state relayed: room for a few full-body trackers. */
    static final int MAX_STATE = 1024;

    private static final class VrPlayer {
        boolean vr;
        float worldScale = 1.0f;
        float height = 1.0f;
    }

    private final Map<UUID, VrPlayer> players = new HashMap<>();
    private Screens screens;

    @Override
    public void onEnable() {
        getServer().getMessenger().registerIncomingPluginChannel(this, CHANNEL, this);
        getServer().getMessenger().registerOutgoingPluginChannel(this, CHANNEL);
        getServer().getPluginManager().registerEvents(this, this);
        screens = new Screens(this);
        screens.enable();
    }

    @Override
    public void onDisable() {
        if (screens != null) {
            screens.disable();
        }
        getServer().getMessenger().unregisterIncomingPluginChannel(this);
        getServer().getMessenger().unregisterOutgoingPluginChannel(this);
        players.clear();
    }

    @EventHandler
    public void onQuit(PlayerQuitEvent event) {
        Player player = event.getPlayer();
        VrPlayer left = players.remove(player.getUniqueId());
        if (left != null && left.vr) {
            relay(player, vrOff(player.getUniqueId()));
        }
    }

    @Override
    public void onPluginMessageReceived(String channel, Player player, byte[] data) {
        if (!CHANNEL.equals(channel) || data.length == 0) {
            return;
        }
        UUID id = player.getUniqueId();
        switch (data[0]) {
            case VERSION -> {
                String hello = new String(data, 1, data.length - 1, StandardCharsets.UTF_8);
                String first = hello.lines().findFirst().orElse("");
                VrPlayer vr = new VrPlayer();
                vr.vr = first.endsWith(" VR");
                players.put(id, vr);
                getLogger().info(player.getName() + " joined with " + first);
                byte[] version = ("HorizonVR-Paper-" + getPluginMeta().getVersion()).getBytes(StandardCharsets.UTF_8);
                byte[] reply = new byte[version.length + 1];
                reply[0] = VERSION;
                System.arraycopy(version, 0, reply, 1, version.length);
                send(player, reply);
                send(player, new byte[] {NETWORK_VERSION, PROTOCOL});
                send(player, new byte[] {REQUEST_DATA});
            }
            case IS_VR_ACTIVE -> {
                VrPlayer vr = players.get(id);
                if (vr == null || data.length < 2) {
                    return;
                }
                vr.vr = data[1] != 0;
                if (!vr.vr) {
                    relay(player, vrOff(id));
                }
            }
            case WORLD_SCALE, HEIGHT -> {
                VrPlayer vr = players.get(id);
                if (vr == null || data.length < 5) {
                    return;
                }
                float value = ByteBuffer.wrap(data, 1, 4).getFloat();
                if (Float.isFinite(value) && value > 0.0f) {
                    if (data[0] == WORLD_SCALE) {
                        vr.worldScale = value;
                    } else {
                        vr.height = value;
                    }
                }
            }
            case PLAYER_STATE -> {
                VrPlayer vr = players.get(id);
                int length = data.length - 1;
                if (vr == null || !vr.vr || length < MIN_STATE || length > MAX_STATE) {
                    return;
                }
                ByteBuffer uber = ByteBuffer.allocate(1 + 16 + length + 8);
                uber.put(UBER);
                uber.putLong(id.getMostSignificantBits());
                uber.putLong(id.getLeastSignificantBits());
                uber.put(data, 1, length);
                uber.putFloat(vr.worldScale);
                uber.putFloat(vr.height);
                relay(player, uber.array());
            }
            default -> {
            }
        }
    }

    private static byte[] vrOff(UUID id) {
        ByteArrayOutputStream bytes = new ByteArrayOutputStream();
        try (DataOutputStream out = new DataOutputStream(bytes)) {
            out.writeByte(IS_VR_ACTIVE);
            out.writeBoolean(false);
            out.writeLong(id.getMostSignificantBits());
            out.writeLong(id.getLeastSignificantBits());
        } catch (IOException impossible) {
            throw new IllegalStateException(impossible);
        }
        return bytes.toByteArray();
    }

    private void send(Player player, byte[] data) {
        player.sendPluginMessage(this, CHANNEL, data);
    }

    /** Sends {@code data} to the players that see {@code from} and listen on the channel. */
    private void relay(Player from, byte[] data) {
        for (Player other : from.getTrackedBy()) {
            if (other.getListeningPluginChannels().contains(CHANNEL)) {
                send(other, Arrays.copyOf(data, data.length));
            }
        }
    }
}
