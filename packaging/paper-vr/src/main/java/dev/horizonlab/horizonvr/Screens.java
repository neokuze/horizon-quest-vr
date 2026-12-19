package dev.horizonlab.horizonvr;

import io.papermc.paper.dialog.Dialog;
import io.papermc.paper.dialog.DialogResponseView;
import io.papermc.paper.registry.data.dialog.ActionButton;
import io.papermc.paper.registry.data.dialog.DialogBase;
import io.papermc.paper.registry.data.dialog.action.DialogAction;
import io.papermc.paper.registry.data.dialog.body.DialogBody;
import io.papermc.paper.registry.data.dialog.input.DialogInput;
import io.papermc.paper.registry.data.dialog.type.DialogType;
import java.io.ByteArrayOutputStream;
import java.io.DataOutputStream;
import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Comparator;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.UUID;
import net.kyori.adventure.text.Component;
import net.kyori.adventure.text.event.ClickCallback;
import net.kyori.adventure.text.format.NamedTextColor;
import net.kyori.adventure.text.serializer.plain.PlainTextComponentSerializer;
import org.bukkit.Bukkit;
import org.bukkit.Location;
import org.bukkit.Material;
import org.bukkit.NamespacedKey;
import org.bukkit.World;
import org.bukkit.block.BlockFace;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.command.TabExecutor;
import org.bukkit.configuration.ConfigurationSection;
import org.bukkit.configuration.file.YamlConfiguration;
import org.bukkit.entity.Entity;
import org.bukkit.entity.ItemFrame;
import org.bukkit.entity.Player;
import org.bukkit.event.EventHandler;
import org.bukkit.event.EventPriority;
import org.bukkit.event.Listener;
import org.bukkit.event.entity.EntityDamageByEntityEvent;
import org.bukkit.event.hanging.HangingBreakByEntityEvent;
import org.bukkit.event.player.PlayerChangedWorldEvent;
import org.bukkit.event.player.PlayerInteractEntityEvent;
import org.bukkit.event.player.PlayerJoinEvent;
import org.bukkit.event.player.PlayerQuitEvent;
import org.bukkit.inventory.EquipmentSlot;
import org.bukkit.inventory.ItemStack;
import org.bukkit.inventory.ShapedRecipe;
import org.bukkit.inventory.meta.BookMeta;
import org.bukkit.inventory.meta.ItemMeta;
import org.bukkit.persistence.PersistentDataContainer;
import org.bukkit.persistence.PersistentDataType;

/**
 * Video screens: a "screen cloth" (crafted, renamed on an anvil to name its screen) hung in item
 * frames; frames side by side on a wall make one screen as big as their rectangle. A screen plays
 * a link (a direct video or a stream), set from its panel (a dialog, opened by clicking it), with
 * a book holding the link, or with {@code /pantalla}. Horizon clients get each world's screens on
 * {@code horizon:screens} and play them in sync; everyone else sees the cloth.
 */
final class Screens implements Listener, TabExecutor {
    static final String CHANNEL = "horizon:screens";
    static final byte PACKET_SCREENS = 0;
    /** Screens are this wide and tall at most, in blocks. */
    static final int MAX_SIDE = 16;
    /** Links kept per screen for the panel's quick buttons. */
    static final int HISTORY = 3;
    /** How near a screen must be to pick it without its name. */
    static final double NEAR = 16.0;

    private final HorizonVrPlugin plugin;
    private final NamespacedKey screenKey;
    private final NamespacedKey ownerKey;
    private final NamespacedKey autoKey;
    private final NamespacedKey recipeKey;
    private final File file;
    /** What each screen plays, by its name in lower case. */
    private final Map<String, State> states = new HashMap<>();
    private int nextAuto = 1;
    /** The screens as last found, every world's. */
    private List<Group> groups = List.of();
    /** Per player: the hash of the screens last sent and when. */
    private final Map<UUID, long[]> sent = new HashMap<>();
    private boolean dirty;

    Screens(HorizonVrPlugin plugin) {
        this.plugin = plugin;
        screenKey = new NamespacedKey(plugin, "screen");
        ownerKey = new NamespacedKey(plugin, "screen_owner");
        autoKey = new NamespacedKey(plugin, "screen_auto");
        recipeKey = new NamespacedKey(plugin, "screen_cloth");
        file = new File(plugin.getDataFolder(), "screens.yml");
    }

    static final class State {
        String url = "";
        /** When the video was at 0 (epoch ms), while playing. */
        long startedAt;
        /** Where it stands paused (ms), or -1 while playing. */
        long pausedAt = -1;
        int volume = 100;
        boolean open;
        final List<String> history = new ArrayList<>();

        long position(long now) {
            return pausedAt >= 0 ? pausedAt : Math.max(0, now - startedAt);
        }
    }

    /** A screen: frames with screen cloth making a rectangle on a wall. */
    record Group(
            World world,
            String name,
            BlockFace face,
            int x,
            int y,
            int z,
            int width,
            int height,
            UUID owner,
            List<ItemFrame> frames) {
        Location center() {
            int[] r = right(face);
            double cx = x + 0.5 + r[0] * (width - 1) / 2.0;
            double cz = z + 0.5 + r[2] * (width - 1) / 2.0;
            double cy = y + 0.5 - (height - 1) / 2.0;
            return new Location(world, cx, cy, cz);
        }

        String key() {
            return name.toLowerCase(Locale.ROOT);
        }
    }

    /** Right as seen facing the wall: up × the frame's facing. */
    static int[] right(BlockFace face) {
        return new int[] {face.getModZ(), 0, -face.getModX()};
    }

    void enable() {
        load();
        ItemStack result = cloth(4);
        ShapedRecipe recipe = new ShapedRecipe(recipeKey, result);
        recipe.shape("WWW", "GRG");
        recipe.setIngredient('W', Material.WHITE_WOOL);
        recipe.setIngredient('G', Material.GLASS_PANE);
        recipe.setIngredient('R', Material.REDSTONE);
        Bukkit.removeRecipe(recipeKey);
        Bukkit.addRecipe(recipe);
        plugin.getServer().getMessenger().registerOutgoingPluginChannel(plugin, CHANNEL);
        plugin.getServer().getPluginManager().registerEvents(this, plugin);
        var command = plugin.getCommand("pantalla");
        if (command != null) {
            command.setExecutor(this);
            command.setTabCompleter(this);
        }
        Bukkit.getScheduler().runTaskTimer(plugin, this::tick, 20L, 10L);
    }

    void disable() {
        save();
        Bukkit.removeRecipe(recipeKey);
        plugin.getServer().getMessenger().unregisterOutgoingPluginChannel(plugin, CHANNEL);
    }

    static Component t(String key, String fallback, Object... args) {
        Component[] parts = new Component[args.length];
        for (int i = 0; i < args.length; i++) {
            parts[i] = args[i] instanceof Component c ? c : Component.text(String.valueOf(args[i]));
        }
        return Component.translatable().key(key).fallback(fallback).arguments(parts).build();
    }

    ItemStack cloth(int amount) {
        ItemStack stack = new ItemStack(Material.WHITE_CARPET, amount);
        ItemMeta meta = stack.getItemMeta();
        meta.itemName(t("horizon.screen.item", "Tela de pantalla"));
        meta.lore(List.of(t("horizon.screen.item.lore", "Cuélgala en marcos; juntas forman una pantalla")
                .color(NamedTextColor.GRAY)));
        meta.getPersistentDataContainer().set(screenKey, PersistentDataType.BYTE, (byte) 1);
        stack.setItemMeta(meta);
        return stack;
    }

    boolean isCloth(ItemStack stack) {
        return stack != null
                && stack.hasItemMeta()
                && stack.getItemMeta().getPersistentDataContainer().has(screenKey, PersistentDataType.BYTE);
    }

    // ---- Finding the screens ----

    private void tick() {
        regroup();
        broadcast(false);
        if (dirty) {
            dirty = false;
            save();
        }
    }

    private void regroup() {
        List<Group> found = new ArrayList<>();
        for (World world : Bukkit.getWorlds()) {
            Map<String, ItemFrame> cells = new HashMap<>();
            for (ItemFrame frame : world.getEntitiesByClass(ItemFrame.class)) {
                BlockFace face = frame.getFacing();
                if (face.getModY() != 0 || !isCloth(frame.getItem())) {
                    continue;
                }
                var b = frame.getLocation().getBlock();
                cells.put(cellKey(face, b.getX(), b.getY(), b.getZ()), frame);
            }
            Set<String> seen = new HashSet<>();
            for (var entry : cells.entrySet()) {
                if (!seen.add(entry.getKey())) {
                    continue;
                }
                List<ItemFrame> part = new ArrayList<>();
                ArrayDeque<ItemFrame> queue = new ArrayDeque<>();
                queue.add(entry.getValue());
                while (!queue.isEmpty()) {
                    ItemFrame f = queue.poll();
                    part.add(f);
                    BlockFace face = f.getFacing();
                    int[] r = right(face);
                    var b = f.getLocation().getBlock();
                    int[][] steps = {{0, 1, 0}, {0, -1, 0}, r, {-r[0], 0, -r[2]}};
                    for (int[] s : steps) {
                        String k = cellKey(face, b.getX() + s[0], b.getY() + s[1], b.getZ() + s[2]);
                        ItemFrame n = cells.get(k);
                        if (n != null && seen.add(k)) {
                            queue.add(n);
                        }
                    }
                }
                Group g = group(world, part);
                if (g != null) {
                    found.add(g);
                }
            }
        }
        groups = found;
    }

    private static String cellKey(BlockFace face, int x, int y, int z) {
        return face.ordinal() + ":" + x + ":" + y + ":" + z;
    }

    /** The screen these connected frames make, or none when they are not a rectangle. */
    private Group group(World world, List<ItemFrame> part) {
        BlockFace face = part.get(0).getFacing();
        int[] r = right(face);
        int minR = Integer.MAX_VALUE, maxR = Integer.MIN_VALUE, minY = Integer.MAX_VALUE, maxY = Integer.MIN_VALUE;
        for (ItemFrame f : part) {
            var b = f.getLocation().getBlock();
            int along = b.getX() * r[0] + b.getZ() * r[2];
            minR = Math.min(minR, along);
            maxR = Math.max(maxR, along);
            minY = Math.min(minY, b.getY());
            maxY = Math.max(maxY, b.getY());
        }
        int width = maxR - minR + 1, height = maxY - minY + 1;
        if (width * height != part.size() || width > MAX_SIDE || height > MAX_SIDE) {
            return null;
        }
        // Reading order: the top row first, left to right.
        part.sort(Comparator.<ItemFrame>comparingInt(f -> -f.getLocation().getBlockY())
                .thenComparingInt(f -> {
                    var b = f.getLocation().getBlock();
                    return b.getX() * r[0] + b.getZ() * r[2];
                }));
        ItemFrame first = part.get(0);
        String name = null;
        UUID owner = null;
        for (ItemFrame f : part) {
            ItemMeta meta = f.getItem().getItemMeta();
            if (meta.hasCustomName()) {
                String n = plain(meta.customName()).trim().replace(' ', '_');
                if (!n.isEmpty()) {
                    name = n;
                    owner = ownerOf(f);
                    break;
                }
            }
        }
        if (name == null) {
            for (ItemFrame f : part) {
                String auto = f.getPersistentDataContainer().get(autoKey, PersistentDataType.STRING);
                if (auto != null) {
                    name = auto;
                    owner = ownerOf(f);
                    break;
                }
            }
        }
        if (name == null) {
            name = "pantalla-" + nextAuto++;
            first.getPersistentDataContainer().set(autoKey, PersistentDataType.STRING, name);
            owner = ownerOf(first);
            dirty = true;
        }
        if (owner == null) {
            for (ItemFrame f : part) {
                owner = ownerOf(f);
                if (owner != null) {
                    break;
                }
            }
        }
        var tl = first.getLocation().getBlock();
        return new Group(world, name, face, tl.getX(), tl.getY(), tl.getZ(), width, height, owner, List.copyOf(part));
    }

    private UUID ownerOf(ItemFrame f) {
        String s = f.getPersistentDataContainer().get(ownerKey, PersistentDataType.STRING);
        try {
            return s == null ? null : UUID.fromString(s);
        } catch (IllegalArgumentException e) {
            return null;
        }
    }

    static String plain(Component c) {
        return c == null ? "" : PlainTextComponentSerializer.plainText().serialize(c);
    }

    private Group groupOf(Entity frame) {
        for (Group g : groups) {
            for (ItemFrame f : g.frames()) {
                if (f.getUniqueId().equals(frame.getUniqueId())) {
                    return g;
                }
            }
        }
        return null;
    }

    private List<Group> named(String name) {
        List<Group> out = new ArrayList<>();
        for (Group g : groups) {
            if (g.name().equalsIgnoreCase(name)) {
                out.add(g);
            }
        }
        return out;
    }

    /** The screen the player looks at, else the nearest one close by. */
    private Group near(Player p) {
        Entity target = p.getTargetEntity((int) NEAR);
        if (target instanceof ItemFrame) {
            Group g = groupOf(target);
            if (g != null) {
                return g;
            }
        }
        Group best = null;
        double bestDistance = NEAR * NEAR;
        for (Group g : groups) {
            if (g.world() != p.getWorld()) {
                continue;
            }
            double d = g.center().distanceSquared(p.getLocation());
            if (d <= bestDistance) {
                bestDistance = d;
                best = g;
            }
        }
        return best;
    }

    State state(String name) {
        return states.computeIfAbsent(name.toLowerCase(Locale.ROOT), k -> new State());
    }

    boolean mayControl(Player p, Group g) {
        return p.isOp() || g.owner() == null || g.owner().equals(p.getUniqueId()) || state(g.name()).open;
    }

    boolean mayManage(Player p, Group g) {
        return p.isOp() || g.owner() == null || g.owner().equals(p.getUniqueId());
    }

    // ---- What screens play ----

    static boolean isLink(String s) {
        String l = s.toLowerCase(Locale.ROOT);
        return (l.startsWith("http://") || l.startsWith("https://")) && s.length() <= 1024 && !s.contains(" ");
    }

    void setLink(State s, String url) {
        s.url = url;
        s.startedAt = System.currentTimeMillis();
        s.pausedAt = -1;
        s.history.remove(url);
        s.history.add(0, url);
        while (s.history.size() > HISTORY) {
            s.history.remove(s.history.size() - 1);
        }
        changed();
    }

    void play(State s) {
        if (s.pausedAt >= 0) {
            s.startedAt = System.currentTimeMillis() - s.pausedAt;
            s.pausedAt = -1;
            changed();
        }
    }

    void pause(State s) {
        if (s.pausedAt < 0 && !s.url.isEmpty()) {
            s.pausedAt = s.position(System.currentTimeMillis());
            changed();
        }
    }

    void stop(State s) {
        s.url = "";
        s.pausedAt = -1;
        changed();
    }

    void seek(State s, long to) {
        long now = System.currentTimeMillis();
        to = Math.max(0, to);
        if (s.pausedAt >= 0) {
            s.pausedAt = to;
        } else {
            s.startedAt = now - to;
        }
        changed();
    }

    private void changed() {
        dirty = true;
        broadcast(true);
    }

    static String time(long ms) {
        long s = ms / 1000;
        return s >= 3600
                ? String.format(Locale.ROOT, "%d:%02d:%02d", s / 3600, s / 60 % 60, s % 60)
                : String.format(Locale.ROOT, "%d:%02d", s / 60, s % 60);
    }

    static String shorten(String url) {
        String u = url.replaceFirst("^https?://", "");
        return u.length() > 48 ? u.substring(0, 22) + "…" + u.substring(u.length() - 22) : u;
    }

    // ---- Horizon clients ----

    private void broadcast(boolean force) {
        long now = System.currentTimeMillis();
        Map<World, byte[]> bodies = new HashMap<>();
        for (Player p : Bukkit.getOnlinePlayers()) {
            if (!p.getListeningPluginChannels().contains(CHANNEL)) {
                continue;
            }
            byte[] body = bodies.computeIfAbsent(p.getWorld(), this::body);
            long hash = Arrays.hashCode(body);
            long[] last = sent.get(p.getUniqueId());
            if (!force && last != null && last[0] == hash && now - last[1] < 5000) {
                continue;
            }
            sent.put(p.getUniqueId(), new long[] {hash, now});
            ByteArrayOutputStream bytes = new ByteArrayOutputStream();
            try (DataOutputStream out = new DataOutputStream(bytes)) {
                out.writeByte(PACKET_SCREENS);
                out.writeLong(now);
                out.write(body);
            } catch (IOException impossible) {
                throw new IllegalStateException(impossible);
            }
            p.sendPluginMessage(plugin, CHANNEL, bytes.toByteArray());
        }
    }

    /** A world's screens: a count, then each one's place and what it plays. */
    private byte[] body(World world) {
        ByteArrayOutputStream bytes = new ByteArrayOutputStream();
        try (DataOutputStream out = new DataOutputStream(bytes)) {
            List<Group> here = groups.stream().filter(g -> g.world() == world).toList();
            writeVarInt(out, here.size());
            for (Group g : here) {
                State s = state(g.name());
                writeString(out, g.name());
                out.writeInt(g.x());
                out.writeInt(g.y());
                out.writeInt(g.z());
                out.writeByte(faceId(g.face()));
                out.writeByte(g.width());
                out.writeByte(g.height());
                writeString(out, s.url);
                out.writeLong(s.startedAt);
                out.writeLong(s.pausedAt);
                out.writeByte(s.volume);
            }
        } catch (IOException impossible) {
            throw new IllegalStateException(impossible);
        }
        return bytes.toByteArray();
    }

    static int faceId(BlockFace face) {
        return switch (face) {
            case NORTH -> 2;
            case SOUTH -> 3;
            case WEST -> 4;
            default -> 5;
        };
    }

    static void writeVarInt(DataOutputStream out, int v) throws IOException {
        while ((v & ~0x7F) != 0) {
            out.writeByte((v & 0x7F) | 0x80);
            v >>>= 7;
        }
        out.writeByte(v);
    }

    static void writeString(DataOutputStream out, String s) throws IOException {
        byte[] b = s.getBytes(StandardCharsets.UTF_8);
        writeVarInt(out, b.length);
        out.write(b);
    }

    // ---- Events ----

    @EventHandler
    public void onJoin(PlayerJoinEvent event) {
        sent.remove(event.getPlayer().getUniqueId());
    }

    @EventHandler
    public void onWorld(PlayerChangedWorldEvent event) {
        sent.remove(event.getPlayer().getUniqueId());
    }

    @EventHandler
    public void onQuit(PlayerQuitEvent event) {
        sent.remove(event.getPlayer().getUniqueId());
    }

    @EventHandler(priority = EventPriority.HIGH, ignoreCancelled = true)
    public void onInteract(PlayerInteractEntityEvent event) {
        if (!(event.getRightClicked() instanceof ItemFrame frame)) {
            return;
        }
        Player p = event.getPlayer();
        if (!isCloth(frame.getItem())) {
            // Hanging cloth: whoever hangs it owns the screen it makes.
            ItemStack hand = p.getInventory().getItem(event.getHand());
            if (frame.getItem().getType() == Material.AIR && isCloth(hand)) {
                frame.getPersistentDataContainer()
                        .set(ownerKey, PersistentDataType.STRING, p.getUniqueId().toString());
            }
            return;
        }
        // A screen's cloth does not turn: a click opens its panel.
        event.setCancelled(true);
        if (event.getHand() != EquipmentSlot.HAND) {
            return;
        }
        regroup();
        Group g = groupOf(frame);
        if (g == null) {
            p.sendActionBar(t("horizon.screen.not_rectangle", "Las telas deben formar un rectángulo")
                    .color(NamedTextColor.RED));
            return;
        }
        ItemStack hand = p.getInventory().getItemInMainHand();
        if (hand.getItemMeta() instanceof BookMeta book && !book.pages().isEmpty()) {
            String link = plain(book.pages().get(0)).trim().split("\\s+")[0];
            if (!mayControl(p, g)) {
                deny(p);
            } else if (isLink(link)) {
                setLink(state(g.name()), link);
                p.sendActionBar(t("horizon.screen.set", "%s: %s", g.name(), shorten(link)));
            } else {
                p.sendActionBar(t("horizon.screen.bad_link", "Eso no es un link (http:// o https://)")
                        .color(NamedTextColor.RED));
            }
            return;
        }
        openPanel(p, g);
    }

    @EventHandler(ignoreCancelled = true)
    public void onDamage(EntityDamageByEntityEvent event) {
        if (event.getEntity() instanceof ItemFrame frame
                && isCloth(frame.getItem())
                && event.getDamager() instanceof Player p) {
            Group g = groupOf(frame);
            if (g != null && !mayManage(p, g)) {
                event.setCancelled(true);
                deny(p);
            }
        }
    }

    @EventHandler(ignoreCancelled = true)
    public void onBreak(HangingBreakByEntityEvent event) {
        if (event.getEntity() instanceof ItemFrame frame
                && isCloth(frame.getItem())
                && event.getRemover() instanceof Player p) {
            Group g = groupOf(frame);
            if (g != null && !mayManage(p, g)) {
                event.setCancelled(true);
                deny(p);
            }
        }
    }

    private void deny(Player p) {
        p.sendActionBar(t("horizon.screen.denied", "Esta pantalla no es tuya").color(NamedTextColor.RED));
    }

    // ---- The panel ----

    void openPanel(Player p, Group g) {
        State s = state(g.name());
        long now = System.currentTimeMillis();
        Component status;
        if (s.url.isEmpty()) {
            status = t("horizon.screen.panel.none", "Sin video. Pega un link y dale a Reproducir.");
        } else if (s.pausedAt >= 0) {
            status = t("horizon.screen.panel.paused", "En pausa en %s: %s", time(s.pausedAt), shorten(s.url));
        } else {
            status = t("horizon.screen.panel.playing", "Reproduciendo desde %s: %s", time(s.position(now)), shorten(s.url));
        }
        boolean control = mayControl(p, g);
        List<DialogBody> body = new ArrayList<>();
        body.add(DialogBody.plainMessage(status, 300));
        if (!control) {
            body.add(DialogBody.plainMessage(
                    t("horizon.screen.panel.locked", "Solo su dueño o un admin pueden cambiarla.").color(NamedTextColor.RED)));
        }
        List<DialogInput> inputs = new ArrayList<>();
        if (control) {
            inputs.add(DialogInput.text("url", t("horizon.screen.panel.link", "Link (.mp4 o .m3u8)"))
                    .width(300)
                    .initial(s.url)
                    .maxLength(1024)
                    .build());
            inputs.add(DialogInput.numberRange("volume", t("horizon.screen.panel.volume", "Volumen"), 0f, 100f)
                    .step(5f)
                    .initial((float) s.volume)
                    .width(300)
                    .build());
            if (mayManage(p, g)) {
                inputs.add(DialogInput.bool("open", t("horizon.screen.panel.open", "Cualquiera puede controlarla"))
                        .initial(s.open)
                        .build());
            }
        }
        List<ActionButton> buttons = new ArrayList<>();
        String name = g.name();
        if (control) {
            buttons.add(button(t("horizon.screen.panel.play", "▶ Reproducir"), name, "play"));
            buttons.add(button(t("horizon.screen.panel.pause", "⏸ Pausa"), name, "pause"));
            buttons.add(button(t("horizon.screen.panel.stop", "⏹ Quitar"), name, "stop"));
            buttons.add(button(t("horizon.screen.panel.back", "⏪ -10 s"), name, "back"));
            buttons.add(button(t("horizon.screen.panel.forward", "⏩ +10 s"), name, "forward"));
            buttons.add(button(t("horizon.screen.panel.restart", "⏮ Al inicio"), name, "restart"));
            for (int i = 0; i < s.history.size(); i++) {
                String url = s.history.get(i);
                if (!url.equals(s.url)) {
                    buttons.add(button(t("horizon.screen.panel.recent", "↺ %s", shorten(url)), name, "recent" + i));
                }
            }
        }
        ActionButton close = ActionButton.builder(t("horizon.screen.panel.close", "Cerrar")).width(100).build();
        DialogBase base = DialogBase.builder(
                        t("horizon.screen.panel.title", "Pantalla %s (%s×%s)", name, g.width(), g.height()))
                .canCloseWithEscape(true)
                .pause(false)
                .afterAction(DialogBase.DialogAfterAction.CLOSE)
                .body(body)
                .inputs(inputs)
                .build();
        DialogType type = buttons.isEmpty()
                ? DialogType.notice(close)
                : DialogType.multiAction(buttons).columns(3).exitAction(close).build();
        p.showDialog(Dialog.create(b -> b.empty().base(base).type(type)));
    }

    private ActionButton button(Component label, String name, String action) {
        boolean wide = action.startsWith("recent");
        return ActionButton.builder(label)
                .width(wide ? 300 : 98)
                .action(DialogAction.customClick(
                        (view, audience) -> {
                            if (audience instanceof Player p) {
                                Bukkit.getScheduler().runTask(plugin, () -> act(p, name, action, view));
                            }
                        },
                        ClickCallback.Options.builder()
                                .uses(ClickCallback.UNLIMITED_USES)
                                .lifetime(Duration.ofMinutes(30))
                                .build()))
                .build();
    }

    private void act(Player p, String name, String action, DialogResponseView view) {
        regroup();
        List<Group> found = named(name);
        if (found.isEmpty()) {
            p.sendActionBar(t("horizon.screen.gone", "La pantalla %s ya no existe", name).color(NamedTextColor.RED));
            return;
        }
        Group g = found.get(0);
        if (!mayControl(p, g)) {
            deny(p);
            return;
        }
        State s = state(name);
        Float volume = view.getFloat("volume");
        if (volume != null) {
            int v = Math.round(Math.max(0f, Math.min(100f, volume)));
            if (v != s.volume) {
                s.volume = v;
                changed();
            }
        }
        Boolean open = view.getBoolean("open");
        if (open != null && mayManage(p, g) && open != s.open) {
            s.open = open;
            changed();
        }
        String url = view.getText("url");
        url = url == null ? "" : url.trim();
        long now = System.currentTimeMillis();
        switch (action) {
            case "play" -> {
                if (!url.isEmpty() && !url.equals(s.url)) {
                    if (!isLink(url)) {
                        p.sendActionBar(t("horizon.screen.bad_link", "Eso no es un link (http:// o https://)")
                                .color(NamedTextColor.RED));
                        break;
                    }
                    setLink(s, url);
                } else {
                    play(s);
                }
            }
            case "pause" -> pause(s);
            case "stop" -> stop(s);
            case "back" -> seek(s, s.position(now) - 10_000);
            case "forward" -> seek(s, s.position(now) + 10_000);
            case "restart" -> seek(s, 0);
            default -> {
                if (action.startsWith("recent")) {
                    int i = Integer.parseInt(action.substring(6));
                    if (i < s.history.size()) {
                        setLink(s, s.history.get(i));
                    }
                }
            }
        }
        openPanel(p, g);
    }

    // ---- /pantalla ----

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        regroup();
        if (args.length >= 1 && args[0].equalsIgnoreCase("lista")) {
            list(sender);
            return true;
        }
        if (!(sender instanceof Player p)) {
            sender.sendMessage(t("horizon.screen.players_only", "Solo jugadores (o usa /pantalla lista)"));
            return true;
        }
        if (args.length >= 1 && args[0].equalsIgnoreCase("tela") && named("tela").isEmpty()) {
            if (!p.isOp()) {
                deny(p);
                return true;
            }
            p.getInventory().addItem(cloth(16));
            return true;
        }
        Group g;
        int rest = 0;
        if (args.length >= 1 && !named(args[0]).isEmpty()) {
            g = named(args[0]).get(0);
            rest = 1;
        } else {
            g = near(p);
            if (g == null) {
                p.sendMessage(t(
                                "horizon.screen.none_near",
                                "No hay ninguna pantalla cerca. Mira una o di su nombre: /pantalla <nombre> <link>")
                        .color(NamedTextColor.RED));
                return true;
            }
        }
        if (args.length == rest) {
            openPanel(p, g);
            return true;
        }
        if (!mayControl(p, g)) {
            deny(p);
            return true;
        }
        State s = state(g.name());
        String what = args[rest];
        long now = System.currentTimeMillis();
        if (isLink(what)) {
            setLink(s, what);
            p.sendMessage(t("horizon.screen.set", "%s: %s", g.name(), shorten(what)));
            return true;
        }
        switch (what.toLowerCase(Locale.ROOT)) {
            case "play", "reproducir" -> play(s);
            case "pausa", "pause" -> pause(s);
            case "quitar", "stop" -> stop(s);
            case "inicio" -> seek(s, 0);
            case "adelantar", "atras" -> {
                long by = args.length > rest + 1 ? parseLong(args[rest + 1], 10) : 10;
                seek(s, s.position(now) + (what.equalsIgnoreCase("atras") ? -by : by) * 1000);
            }
            case "volumen" -> {
                if (args.length > rest + 1) {
                    s.volume = (int) Math.max(0, Math.min(100, parseLong(args[rest + 1], s.volume)));
                    changed();
                }
            }
            case "publica", "privada" -> {
                if (!mayManage(p, g)) {
                    deny(p);
                    return true;
                }
                s.open = what.equalsIgnoreCase("publica");
                changed();
            }
            default -> {
                p.sendMessage(t(
                                "horizon.screen.usage",
                                "Uso: /pantalla [nombre] <link | pausa | play | quitar | inicio | adelantar s | atras s | volumen 0-100 | publica | privada>")
                        .color(NamedTextColor.RED));
                return true;
            }
        }
        p.sendActionBar(t("horizon.screen.done", "%s: hecho", g.name()));
        return true;
    }

    private static long parseLong(String s, long otherwise) {
        try {
            return Long.parseLong(s);
        } catch (NumberFormatException e) {
            return otherwise;
        }
    }

    private void list(CommandSender sender) {
        if (groups.isEmpty()) {
            sender.sendMessage(t("horizon.screen.list.empty", "No hay pantallas. Cuelga telas de pantalla en marcos."));
            return;
        }
        sender.sendMessage(t("horizon.screen.list.title", "Pantallas:").color(NamedTextColor.GOLD));
        for (Group g : groups) {
            State s = state(g.name());
            Component playing = s.url.isEmpty()
                    ? t("horizon.screen.list.idle", "sin video")
                    : Component.text(shorten(s.url));
            sender.sendMessage(t(
                    "horizon.screen.list.entry",
                    "%s (%s×%s) en %s %s %s %s: %s",
                    g.name(),
                    g.width(),
                    g.height(),
                    g.world().getName(),
                    g.x(),
                    g.y(),
                    g.z(),
                    playing));
        }
    }

    @Override
    public List<String> onTabComplete(CommandSender sender, Command command, String label, String[] args) {
        List<String> verbs = List.of("pausa", "play", "quitar", "inicio", "adelantar", "atras", "volumen", "publica", "privada");
        List<String> out = new ArrayList<>();
        if (args.length == 1) {
            out.add("lista");
            if (sender.isOp()) {
                out.add("tela");
            }
            for (Group g : groups) {
                out.add(g.name());
            }
            out.addAll(verbs);
        } else if (args.length == 2 && !named(args[0]).isEmpty()) {
            out.addAll(verbs);
        }
        String prefix = args[args.length - 1].toLowerCase(Locale.ROOT);
        out.removeIf(s -> !s.toLowerCase(Locale.ROOT).startsWith(prefix));
        return out;
    }

    // ---- Saving ----

    private void load() {
        if (!file.exists()) {
            return;
        }
        YamlConfiguration yaml = YamlConfiguration.loadConfiguration(file);
        nextAuto = yaml.getInt("next", 1);
        ConfigurationSection all = yaml.getConfigurationSection("screens");
        if (all == null) {
            return;
        }
        for (String key : all.getKeys(false)) {
            ConfigurationSection c = all.getConfigurationSection(key);
            if (c == null) {
                continue;
            }
            State s = new State();
            s.url = c.getString("url", "");
            s.startedAt = c.getLong("started");
            s.pausedAt = c.getLong("paused", -1);
            s.volume = c.getInt("volume", 100);
            s.open = c.getBoolean("open");
            s.history.addAll(c.getStringList("history"));
            states.put(key, s);
        }
    }

    private void save() {
        YamlConfiguration yaml = new YamlConfiguration();
        yaml.set("next", nextAuto);
        for (var e : states.entrySet()) {
            State s = e.getValue();
            String k = "screens." + e.getKey();
            yaml.set(k + ".url", s.url);
            yaml.set(k + ".started", s.startedAt);
            yaml.set(k + ".paused", s.pausedAt);
            yaml.set(k + ".volume", s.volume);
            yaml.set(k + ".open", s.open);
            yaml.set(k + ".history", s.history);
        }
        try {
            plugin.getDataFolder().mkdirs();
            yaml.save(file);
        } catch (IOException e) {
            plugin.getLogger().warning("screens.yml: " + e.getMessage());
        }
    }
}
