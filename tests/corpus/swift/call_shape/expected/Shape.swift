func shape(list: [Int]) {
    let first = list[0]
    let all = fetch(0)
    launch(1) { print($0) }
    launch(2) { start() } completion: { finish() }
    run?(3)
    list?.run(4)
}
