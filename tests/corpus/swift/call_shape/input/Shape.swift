func shape(list: [Int]) {
    let first = list[0]
    let all = list(0)
    run(1) { print($0) }
    run(2) { start() } completion: { finish() }
    run?(3)
    list?.run(4)
}
