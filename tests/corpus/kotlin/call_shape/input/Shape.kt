fun shape(x: Thing?) {
    val names = listOf<String>("a", "b")
    run(1) { println(it) }
    run(2) outer@{ return@outer }
    run { println("lambda only") }
    x?.f(3)
}
