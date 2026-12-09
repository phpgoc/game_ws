package com.example.langameserver

data class GameServerProfile(
    val id: String,
    val gameNameRes: Int,
    val serviceTitleRes: Int,
    val port: Int,
)

object GameServerProfiles {
    val OFFICIAL = GameServerProfile(
        id = "official_server",
        gameNameRes = R.string.game_official,
        serviceTitleRes = R.string.title_official_ws_service,
        port = 9001,
    )
    val UNOFFICIAL = GameServerProfile(
        id = "ws_server",
        gameNameRes = R.string.game_unofficial,
        serviceTitleRes = R.string.title_unofficial_ws_service,
        port = 9003,
    )
    val P2P = GameServerProfile(
        id = "p2p",
        gameNameRes = R.string.game_p2p,
        serviceTitleRes = R.string.title_p2p_ws_service,
        port = 9005,
    )
}

val ActiveGameServer: GameServerProfile = when (BuildConfig.GAME_ID) {
    GameServerProfiles.OFFICIAL.id -> GameServerProfiles.OFFICIAL
    GameServerProfiles.UNOFFICIAL.id -> GameServerProfiles.UNOFFICIAL
    GameServerProfiles.P2P.id -> GameServerProfiles.P2P
    else -> error("Unknown server: ${BuildConfig.GAME_ID}")
}.copy(port = BuildConfig.SERVER_PORT)
