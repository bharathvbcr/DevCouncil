class Widget {
    [string]$Name
}

function Get-Widget {
    param([Widget]$Item, [string]$Name)
    return $Name
}

function Invoke-Probe {
    Get-Widget -Name "x"
}
