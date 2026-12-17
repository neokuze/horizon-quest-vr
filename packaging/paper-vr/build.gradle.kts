// HorizonVR: a Paper plugin that relays VR players' head and hands (`vivecraft:data`), so Horizon Quest
// players show as VR players on a Paper server. Build: gradle build -PpluginVersion=0.0.1
plugins {
    java
}

group = "dev.horizonlab"
version = (findProperty("pluginVersion") as String?) ?: "0.0.0-dev"

repositories {
    mavenCentral()
    maven("https://repo.papermc.io/repository/maven-public/")
}

dependencies {
    compileOnly("io.papermc.paper:paper-api:26.3.build.277-stable")
}

tasks.withType<JavaCompile> {
    options.encoding = "UTF-8"
    // Minecraft 26.x runs on Java 25.
    options.release.set(25)
}

tasks.processResources {
    val version = project.version.toString()
    inputs.property("version", version)
    filesMatching("plugin.yml") {
        expand("version" to version)
    }
}

tasks.jar {
    archiveFileName.set("HorizonVR-${project.version}.jar")
}
