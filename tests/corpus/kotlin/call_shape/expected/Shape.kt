fun shape(x: Thing?) {
    val names = mutableListOf<String>("a", "b")
    launch(1) { println(it) }
    launch(2) outer@{ return@outer }
    run { println("lambda only") }
    x?.g(3)
}
